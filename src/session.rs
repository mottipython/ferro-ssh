use crate::profiles::ConnectionProfile;
use crate::security::{KnownHostsManager, SecureSecret};
use crate::terminal::TerminalScreen;
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use zeroize::Zeroize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    Connecting,
    Connected,
    Disconnected(String),
}

#[derive(Debug, Clone)]
pub enum PromptType {
    HostFingerprint {
        host: String,
        port: u16,
        key_type: String,
        fingerprint: String,
    },
    Password {
        user: String,
        host: String,
    },
}

#[allow(dead_code)]
pub struct SshSession {
    pub id: String,
    pub profile: ConnectionProfile,
    pub screen: TerminalScreen,
    pub status: SessionStatus,
    pub active_prompt: Option<PromptType>,
    pty_writer: Option<Box<dyn Write + Send>>,
    pty_master: Option<Box<dyn MasterPty + Send>>,
    rx_bytes: Receiver<Vec<u8>>,
    tx_write: Sender<Vec<u8>>,
    raw_buffer_history: String,
    session_kh_path: Option<PathBuf>,
    session_kh_seed_len: usize,
    user_known_hosts_path: PathBuf,
    pending_save_known_host: bool,
}

fn create_ephemeral_known_hosts(source: &Path, id: &str) -> Result<(PathBuf, usize), String> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let safe_id: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let temp_path = std::env::temp_dir().join(format!("ferro-ssh-kh-{}-{}-{}.tmp", std::process::id(), safe_id, ts));
    let mut seed = if source.exists() {
        fs::read(source).unwrap_or_default()
    } else {
        Vec::new()
    };
    if !seed.is_empty() && !seed.ends_with(b"\n") {
        seed.push(b'\n');
    }
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&temp_path)
        .map_err(|e| format!("Failed to create temporary known_hosts: {}", e))?;
    file.write_all(&seed)
        .map_err(|e| format!("Failed to seed temporary known_hosts: {}", e))?;
    Ok((temp_path, seed.len()))
}

#[allow(dead_code)]
impl SshSession {
    pub fn new(profile: ConnectionProfile, cols: u16, rows: u16) -> Result<Self, String> {
        Self::new_with_known_hosts(profile, cols, rows, KnownHostsManager::default_path())
    }

    pub fn new_with_known_hosts(
        profile: ConnectionProfile,
        cols: u16,
        rows: u16,
        user_known_hosts_path: PathBuf,
    ) -> Result<Self, String> {
        let (temp_kh_path, seed_len) =
            create_ephemeral_known_hosts(&user_known_hosts_path, &profile.id)?;
        let pty_system = native_pty_system();
        let pty_pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("Failed to allocate PTY: {}", e))?;

        // Build OpenSSH command with clean, vector-based arguments (no shell injection)
        let mut cmd = CommandBuilder::new("ssh");
        cmd.arg("-p");
        cmd.arg(profile.port.to_string());
        // Isolate host-key writes in a per-session known_hosts file so "Accept Once"
        // never permanently modifies the user's ~/.ssh/known_hosts.
        cmd.arg("-o");
        cmd.arg(format!("UserKnownHostsFile={}", temp_kh_path.display()));

        // Identity key if specified
        if let Some(key_path) = &profile.key_path {
            cmd.arg("-i");
            cmd.arg(key_path.to_string_lossy().to_string());
        }

        // Setup local tunnels if enabled
        for tunnel in &profile.tunnels {
            if tunnel.enabled {
                cmd.arg("-L");
                cmd.arg(format!("{}:{}:{}", tunnel.local_port, tunnel.remote_host, tunnel.remote_port));
            }
        }

        // Host specification with option-injection guard
        cmd.arg("--");
        cmd.arg(format!("{}@{}", profile.username, profile.host));

        let slave = pty_pair.slave;
        let _child = slave
            .spawn_command(cmd)
            .map_err(|e| format!("Failed to spawn SSH process: {}", e))?;

        let mut reader = pty_pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("Failed to clone PTY reader: {}", e))?;
        let mut writer = pty_pair
            .master
            .take_writer()
            .map_err(|e| format!("Failed to acquire PTY writer: {}", e))?;

        let (tx_to_gui, rx_bytes) = channel::<Vec<u8>>();
        let (tx_write, rx_from_gui) = channel::<Vec<u8>>();

        // Background reader thread: reads from SSH PTY and sends to GUI
        let tx_reader = tx_to_gui.clone();
        thread::Builder::new()
            .name("ssh-pty-reader".to_string())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break, // EOF, process exited
                        Ok(n) => {
                            if tx_reader.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn reader thread: {}", e))?;

        // Background writer thread: receives keystrokes from GUI and writes to PTY.
        // Incoming sensitive data (passwords, input) is zeroized immediately after writing.
        thread::Builder::new()
            .name("ssh-pty-writer".to_string())
            .spawn(move || {
                while let Ok(mut data) = rx_from_gui.recv() {
                    let _ = writer.write_all(&data);
                    let _ = writer.flush();
                    data.zeroize();
                }
            })
            .map_err(|e| format!("Failed to spawn writer thread: {}", e))?;

        Ok(Self {
            id: profile.id.clone(),
            profile,
            screen: TerminalScreen::new(cols as usize, rows as usize),
            status: SessionStatus::Connecting,
            active_prompt: None,
            pty_writer: None,
            pty_master: Some(pty_pair.master),
            rx_bytes,
            tx_write,
            raw_buffer_history: String::new(),
            session_kh_path: Some(temp_kh_path),
            session_kh_seed_len: seed_len,
            user_known_hosts_path,
            pending_save_known_host: false,
        })
    }

    pub fn known_hosts_path(&self) -> Option<PathBuf> {
        self.session_kh_path.clone()
    }

    fn sync_accepted_known_host(&mut self) {
        if !self.pending_save_known_host {
            return;
        }
        let Some(ref temp_path) = self.session_kh_path else {
            self.pending_save_known_host = false;
            return;
        };
        let Ok(bytes) = fs::read(temp_path) else {
            return;
        };
        if bytes.len() <= self.session_kh_seed_len {
            return;
        }
        let added = String::from_utf8_lossy(&bytes[self.session_kh_seed_len..]);
        let trimmed = added.trim();
        if !trimmed.is_empty()
            && KnownHostsManager::new(Some(self.user_known_hosts_path.clone()))
                .add_known_host(trimmed)
                .is_ok()
        {
            self.pending_save_known_host = false;
            self.session_kh_seed_len = bytes.len();
        }
    }

    /// Pumps incoming bytes from background reader into the terminal screen
    /// and scans for password or host fingerprint confirmation prompts.
    pub fn update(&mut self) {
        self.sync_accepted_known_host();
        let mut new_text = String::new();
        while let Ok(bytes) = self.rx_bytes.try_recv() {
            self.screen.process_bytes(&bytes);
            if let Ok(s) = std::str::from_utf8(&bytes) {
                new_text.push_str(s);
            }
        }

        if !new_text.is_empty() {
            self.raw_buffer_history.push_str(&new_text);
            if self.raw_buffer_history.len() > 8192 {
                let mut cut = self.raw_buffer_history.len() - 4096;
                while !self.raw_buffer_history.is_char_boundary(cut) && cut < self.raw_buffer_history.len() {
                    cut += 1;
                }
                self.raw_buffer_history.drain(..cut);
            }

            self.inspect_prompts();
        }
    }

    fn inspect_prompts(&mut self) {
        let text = &self.raw_buffer_history;

        // Check for host key fingerprint prompt:
        // Example: "The authenticity of host '...' can't be established.\n... key fingerprint is SHA256:...\nAre you sure you want to continue connecting (yes/no/[fingerprint])?"
        if text.contains("authenticity of host") && text.contains("Are you sure you want to continue connecting") {
            if self.active_prompt.is_none() {
                let fingerprint = extract_fingerprint(text)
                    .unwrap_or_else(|| "SHA256:Unknown".to_string());
                let key_type = extract_key_type(text)
                    .unwrap_or_else(|| "ED25519".to_string());

                self.active_prompt = Some(PromptType::HostFingerprint {
                    host: self.profile.host.clone(),
                    port: self.profile.port,
                    key_type,
                    fingerprint,
                });
            }
        }

        // Check for password prompt:
        // Example: "user@host's password:" or "Password:"
        if (text.ends_with("password: ") || text.ends_with("Password: ") || text.ends_with("password:") || text.ends_with("Password:"))
            && self.active_prompt.is_none()
        {
            self.active_prompt = Some(PromptType::Password {
                user: self.profile.username.clone(),
                host: self.profile.host.clone(),
            });
        }

        // If shell prompt is active (e.g., "$ ", "# ", "> "), mark as Connected
        if (text.ends_with("$ ") || text.ends_with("# ") || text.ends_with("> ") || text.contains("Last login:"))
            && self.status == SessionStatus::Connecting
        {
            self.status = SessionStatus::Connected;
            self.active_prompt = None;
        }
    }

    /// User answers fingerprint prompt
    pub fn answer_fingerprint(&mut self, accept_and_save: bool, accept_once: bool) {
        self.raw_buffer_history.clear();
        if accept_and_save || accept_once {
            self.pending_save_known_host = accept_and_save;
            // Send "yes\n" to SSH process; only "Accept & Save" syncs into ~/.ssh/known_hosts.
            self.send_input(b"yes\n");
            self.active_prompt = None;
        } else {
            // Reject: send "no\n"
            self.pending_save_known_host = false;
            self.send_input(b"no\n");
            self.active_prompt = None;
            self.status = SessionStatus::Disconnected("Host key rejected by user".to_string());
        }
    }

    /// User sends password with immediate buffer zeroization
    pub fn send_password(&mut self, secret: &SecureSecret) {
        let mut bytes = secret.as_str().as_bytes().to_vec();
        bytes.push(b'\n');
        self.send_input(&bytes);
        bytes.zeroize();
        self.active_prompt = None;
        self.raw_buffer_history.clear();
    }

    /// Send raw bytes to the PTY
    pub fn send_input(&self, data: &[u8]) {
        let _ = self.tx_write.send(data.to_vec());
    }

    /// Handle terminal window resize
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.screen.resize(cols as usize, rows as usize);
        if let Some(master) = &self.pty_master {
            let _ = master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
    }
}

pub fn extract_fingerprint(text: &str) -> Option<String> {
    if let Some(idx) = text.find("SHA256:") {
        let sub = &text[idx..];
        let end = sub.find(|c: char| c.is_whitespace() || c == '.' || c == '\n').unwrap_or(sub.len());
        return Some(sub[..end].to_string());
    }
    None
}

pub fn extract_key_type(text: &str) -> Option<String> {
    for kt in &["ED25519", "RSA", "ECDSA", "DSA"] {
        if text.to_uppercase().contains(kt) {
            return Some(kt.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_prompt_appears_after_accepting_fingerprint() {
        let (tx_to_gui, rx_bytes) = channel::<Vec<u8>>();
        let (tx_write, rx_from_gui) = channel::<Vec<u8>>();
        let mut s = SshSession {
            id: "test".into(),
            profile: ConnectionProfile::default(),
            screen: TerminalScreen::new(80, 24),
            status: SessionStatus::Connecting,
            active_prompt: None,
            pty_writer: None,
            pty_master: None,
            rx_bytes,
            tx_write,
            raw_buffer_history: String::new(),
            session_kh_path: None,
            session_kh_seed_len: 0,
            user_known_hosts_path: PathBuf::new(),
            pending_save_known_host: false,
        };

        tx_to_gui
            .send(b"The authenticity of host 'h' can't be established.\nED25519 key fingerprint is SHA256:abc.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ".to_vec())
            .unwrap();
        s.update();
        assert!(matches!(s.active_prompt, Some(PromptType::HostFingerprint { .. })));

        s.answer_fingerprint(true, false);
        assert_eq!(rx_from_gui.recv().unwrap(), b"yes\n");
        assert!(s.active_prompt.is_none());

        tx_to_gui
            .send(b"Warning: Permanently added 'h' (ED25519) to the list of known hosts.\nu@h's password: ".to_vec())
            .unwrap();
        s.update();
        assert!(matches!(s.active_prompt, Some(PromptType::Password { .. })));
    }

    #[test]
    fn accept_once_never_persists_to_user_known_hosts() {
        let dir = std::env::temp_dir().join(format!("ferro_once_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let real_kh = dir.join("known_hosts");
        fs::write(&real_kh, "existing ssh-ed25519 AAAA\n").unwrap();
        let temp_kh = dir.join("ephemeral_kh");
        fs::write(&temp_kh, "existing ssh-ed25519 AAAA\n").unwrap();
        let seed_len = fs::read(&temp_kh).unwrap().len();

        let (_tx_in, rx_bytes) = channel();
        let (tx_write, _rx_out) = channel();
        let mut s = SshSession {
            id: "once".into(),
            profile: ConnectionProfile::default(),
            screen: TerminalScreen::new(80, 24),
            status: SessionStatus::Connecting,
            active_prompt: None,
            pty_writer: None,
            pty_master: None,
            rx_bytes,
            tx_write,
            raw_buffer_history: String::new(),
            session_kh_path: Some(temp_kh.clone()),
            session_kh_seed_len: seed_len,
            user_known_hosts_path: real_kh.clone(),
            pending_save_known_host: false,
        };

        s.answer_fingerprint(false, true);
        // Simulate OpenSSH writing accepted key to the ephemeral known_hosts file.
        let mut buf = fs::read(&temp_kh).unwrap();
        buf.extend_from_slice(b"temp.example ssh-ed25519 BBBB\n");
        fs::write(&temp_kh, &buf).unwrap();
        s.update();
        drop(s);

        let persisted = fs::read_to_string(&real_kh).unwrap();
        assert!(!persisted.contains("temp.example"));
        assert!(!temp_kh.exists());

        // Now verify "Accept & Save" DOES persist into user_known_hosts_path.
        fs::write(&temp_kh, "existing ssh-ed25519 AAAA\n").unwrap();
        let (_tx2, rx2) = channel();
        let (tx_w2, _rx_w2) = channel();
        let mut s2 = SshSession {
            id: "save".into(),
            profile: ConnectionProfile::default(),
            screen: TerminalScreen::new(80, 24),
            status: SessionStatus::Connecting,
            active_prompt: None,
            pty_writer: None,
            pty_master: None,
            rx_bytes: rx2,
            tx_write: tx_w2,
            raw_buffer_history: String::new(),
            session_kh_path: Some(temp_kh.clone()),
            session_kh_seed_len: seed_len,
            user_known_hosts_path: real_kh.clone(),
            pending_save_known_host: false,
        };
        s2.answer_fingerprint(true, false);
        let mut buf2 = fs::read(&temp_kh).unwrap();
        buf2.extend_from_slice(b"saved.example ssh-ed25519 CCCC\n");
        fs::write(&temp_kh, &buf2).unwrap();
        s2.update();
        drop(s2);

        let persisted2 = fs::read_to_string(&real_kh).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(persisted2.contains("saved.example ssh-ed25519 CCCC"));
    }
}

impl Drop for SshSession {
    fn drop(&mut self) {
        self.sync_accepted_known_host();
        if let Some(ref temp_path) = self.session_kh_path {
            let _ = fs::remove_file(temp_path);
        }
    }
}
