use crate::security::shell_quote;
use crate::session::SshSession;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub permissions: String,
    pub modified: String,
}

pub struct SftpBrowser {
    pub host: String,
    pub port: u16,
    pub username: String,
    /// The session's own list, which also holds a host key accepted only once.
    pub known_hosts: Option<PathBuf>,
    pub current_path: String,
    pub entries: Vec<RemoteFileEntry>,
    pub status_message: Option<String>,
    pub is_loading: bool,
}

impl SftpBrowser {
    pub fn new(host: String, port: u16, username: String, known_hosts: Option<PathBuf>) -> Self {
        Self {
            host,
            port,
            username,
            known_hosts,
            current_path: "/home".to_string(),
            entries: Vec::new(),
            status_message: None,
            is_loading: false,
        }
    }

    /// Whether this browser shows the session's server, not the one of another tab.
    pub fn belongs_to(&self, session: &SshSession) -> bool {
        let p = &session.profile;
        self.host == p.host && self.port == p.port && self.username == p.username && self.known_hosts == session.known_hosts_path()
    }

    /// Refresh file list in `current_path` using ssh with safe vector arguments
    pub fn refresh_directory(&mut self) -> Result<(), String> {
        self.is_loading = true;

        let mut cmd = Command::new("ssh");
        cmd.args(self.known_hosts_option());
        cmd.arg("-p").arg(self.port.to_string());
        cmd.arg("--");
        cmd.arg(format!("{}@{}", self.username, self.host));
        // Safe argument: non-interactive ls command with POSIX single-quoted path
        // to prevent remote shell command breakout or metacharacter injection.
        cmd.arg(format!("ls -la {}", shell_quote(&self.current_path)));

        let output = cmd.output().map_err(|e| format!("SSH command failed: {}", e))?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            self.is_loading = false;
            return Err(format!("Failed to list remote directory: {}", err));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        self.entries = parse_ls_output(&stdout);
        self.is_loading = false;
        self.status_message = Some(format!("Loaded {} items in {}", self.entries.len(), self.current_path));
        Ok(())
    }

    /// Lists the directory again. If that fails the old list goes, as it may be another directory's.
    pub fn refresh(&mut self) {
        if let Err(e) = self.refresh_directory() {
            self.is_loading = false;
            self.entries.clear();
            self.status_message = Some(e.trim().to_string());
        }
    }

    /// Shows how a transfer ended.
    pub fn report(&mut self, what: &str, result: Result<(), String>) {
        self.status_message = Some(match result {
            Ok(()) => format!("{what} finished"),
            Err(e) => format!("{what} failed: {}", e.trim()),
        });
    }

    pub fn navigate(&mut self, folder: &str) {
        if folder == ".." {
            let parent = Path::new(&self.current_path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| "/".to_string());
            self.current_path = if parent.is_empty() { "/".to_string() } else { parent };
        } else if self.current_path == "/" {
            self.current_path = format!("/{}", folder);
        } else {
            self.current_path = format!("{}/{}", self.current_path.trim_end_matches('/'), folder);
        }
        self.refresh();
    }

    fn known_hosts_option(&self) -> Vec<String> {
        match &self.known_hosts {
            Some(path) => vec!["-o".into(), format!("UserKnownHostsFile={}", path.display())],
            None => Vec::new(),
        }
    }

    fn run_sftp_batch(&self, batch_line: &str) -> Result<(), String> {
        let host = self
            .host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&self.host);
        let mut child = Command::new("sftp")
            .arg("-b")
            .arg("-")
            .args(self.known_hosts_option())
            .arg("-P")
            .arg(self.port.to_string())
            .arg("--")
            .arg(format!("{}@{}", self.username, host))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to run sftp: {}", e))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(batch_line.as_bytes())
                .map_err(|e| format!("Failed to write sftp batch command: {}", e))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| format!("Failed to wait for sftp: {}", e))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).to_string())
        }
    }

    /// Download remote file to local destination via SFTP protocol (no remote shell)
    pub fn download_file(&self, remote_file: &str, local_dest: &Path) -> Result<(), String> {
        let full_remote = format!("{}/{}", self.current_path.trim_end_matches('/'), remote_file);
        let batch = build_sftp_transfer_command("get", &full_remote, &local_dest.to_string_lossy())?;
        self.run_sftp_batch(&batch)
    }

    /// Upload local file to remote destination via SFTP protocol (no remote shell)
    pub fn upload_file(&self, local_src: &Path, remote_dest_name: &str) -> Result<(), String> {
        let full_remote = format!("{}/{}", self.current_path.trim_end_matches('/'), remote_dest_name);
        let batch = build_sftp_transfer_command("put", &local_src.to_string_lossy(), &full_remote)?;
        self.run_sftp_batch(&batch)
    }
}

/// Inside quotes sftp takes `*`, `?` and `[` as they are; escaping them changes the name.
fn sftp_batch_quote(path: &str) -> Result<String, String> {
    if path.contains(['\r', '\n', '\0']) {
        return Err("Invalid control character in file path".to_string());
    }
    let normalized = if path.starts_with('-') {
        format!("./{}", path)
    } else {
        path.to_string()
    };
    let mut out = String::with_capacity(normalized.len() + 2);
    out.push('"');
    for ch in normalized.chars() {
        if matches!(ch, '\\' | '"') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    Ok(out)
}

fn build_sftp_transfer_command(op: &str, src: &str, dst: &str) -> Result<String, String> {
    Ok(format!("{} {} {}\n", op, sftp_batch_quote(src)?, sftp_batch_quote(dst)?))
}

fn is_month_abbrev(s: &str) -> bool {
    matches!(
        s,
        "Jan" | "Feb" | "Mar" | "Apr" | "May" | "Jun" | "Jul" | "Aug" | "Sep" | "Oct" | "Nov" | "Dec"
    )
}

fn is_day_token(s: &str) -> bool {
    (1..=2).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_time_or_year_token(s: &str) -> bool {
    (s.len() == 5 && s.as_bytes()[2] == b':' && s[..2].bytes().all(|b| b.is_ascii_digit()) && s[3..].bytes().all(|b| b.is_ascii_digit()))
        || (s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()))
}

fn is_iso_date_token(s: &str) -> bool {
    s.len() == 10
        && s.as_bytes()[4] == b'-'
        && s.as_bytes()[7] == b'-'
        && s[..4].bytes().all(|b| b.is_ascii_digit())
        && s[5..7].bytes().all(|b| b.is_ascii_digit())
        && s[8..].bytes().all(|b| b.is_ascii_digit())
}

struct ParsedLsLine {
    entry: RemoteFileEntry,
    symlink_target: Option<String>,
}

fn extract_ls_entry(line: &str) -> Option<ParsedLsLine> {
    let mut spans: Vec<(usize, usize, &str)> = Vec::new();
    let mut in_tok = false;
    let mut tok_start = 0;
    for (idx, c) in line.char_indices() {
        if c.is_whitespace() {
            if in_tok {
                spans.push((tok_start, idx, &line[tok_start..idx]));
                in_tok = false;
            }
        } else if !in_tok {
            tok_start = idx;
            in_tok = true;
        }
    }
    if in_tok {
        spans.push((tok_start, line.len(), &line[tok_start..]));
    }

    let perms = spans.first()?.2;
    let first_ch = perms.chars().next()?;
    if perms.len() < 10 || !matches!(first_ch, '-' | 'd' | 'l' | 'c' | 'b' | 'p' | 's') {
        return None;
    }

    // Locate the timestamp starting after permissions + link + owner/group (+ optional space in group).
    let mut date_idx = None;
    let mut date_end_tok = 0usize;
    for i in 4..spans.len() {
        if i + 2 < spans.len()
            && is_month_abbrev(spans[i].2)
            && is_day_token(spans[i + 1].2)
            && is_time_or_year_token(spans[i + 2].2)
        {
            date_idx = Some(i);
            date_end_tok = i + 2;
            break;
        }
        if i + 1 < spans.len()
            && is_iso_date_token(spans[i].2)
            && spans[i + 1].2.contains(':')
        {
            date_idx = Some(i);
            date_end_tok = i + 1;
            break;
        }
    }

    let date_start = date_idx?;
    let time_end_byte = spans[date_end_tok].1;
    // Consume only the single separator space between timestamp and filename so leading spaces survive.
    let name_start = if line.as_bytes().get(time_end_byte) == Some(&b' ') {
        time_end_byte + 1
    } else {
        return None;
    };
    if name_start >= line.len() {
        return None;
    }

    let raw_name = &line[name_start..];
    let (name, symlink_target) = if perms.starts_with('l') {
        match raw_name.split_once(" -> ") {
            Some((link, target)) => (link, Some(target.to_string())),
            None => (raw_name, None),
        }
    } else {
        (raw_name, None)
    };

    if name.is_empty() || name == "." {
        return None;
    }

    let size_tok = spans[date_start - 1].2;
    let is_device = perms.starts_with('c') || perms.starts_with('b');
    let size: u64 = if is_device && date_start >= 2 && spans[date_start - 2].2.ends_with(',') {
        0
    } else {
        size_tok.parse().unwrap_or(0)
    };

    let modified = if date_end_tok == date_start + 2 {
        format!("{} {} {}", spans[date_start].2, spans[date_start + 1].2, spans[date_start + 2].2)
    } else {
        format!("{} {}", spans[date_start].2, spans[date_start + 1].2)
    };

    let is_dir = perms.starts_with('d')
        || symlink_target
            .as_deref()
            .is_some_and(|t| t.ends_with('/'));

    Some(ParsedLsLine {
        entry: RemoteFileEntry {
            name: name.to_string(),
            is_dir,
            size,
            permissions: perms.to_string(),
            modified,
        },
        symlink_target,
    })
}

/// Parses the output of non-interactive `ls -la` safely into structured entries.
/// Resilient against malformed lines, irregular spacing, unicode filenames, and missing fields.
pub fn parse_ls_output(stdout: &str) -> Vec<RemoteFileEntry> {
    let mut parsed: Vec<ParsedLsLine> = stdout.lines().filter_map(extract_ls_entry).collect();
    let dir_names: std::collections::HashSet<String> = parsed
        .iter()
        .filter(|p| p.entry.is_dir)
        .map(|p| p.entry.name.clone())
        .collect();
    for item in &mut parsed {
        if let Some(target) = item.symlink_target.as_deref() {
            let trimmed = target.trim_end_matches('/');
            if dir_names.contains(trimmed) {
                item.entry.is_dir = true;
            }
        }
    }
    let mut entries: Vec<RemoteFileEntry> = parsed.into_iter().map(|p| p.entry).collect();

    // Sort: directories strictly precede non-directories, with parent ".." first among dirs
    entries.sort_by(|a, b| {
        if a.name == b.name && a.is_dir == b.is_dir {
            return std::cmp::Ordering::Equal;
        }
        // Directories always precede non-directories
        if a.is_dir != b.is_dir {
            return if a.is_dir {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
        // Among directories, parent ".." always comes first
        if a.is_dir {
            if a.name == ".." {
                return std::cmp::Ordering::Less;
            }
            if b.name == ".." {
                return std::cmp::Ordering::Greater;
            }
        }
        // Alphabetical sort within the same entry type
        a.name.cmp(&b.name)
    });

    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ls_output_strips_symlink_targets_and_preserves_spaces() {
        let ls = "\
total 16
drwxr-xr-x 2 user group 4096 Oct 23 12:00 ..
-rw-r--r-- 1 user group  123 Oct 23 12:00 report  final.txt
lrwxrwxrwx 1 user group   11 Oct 23 12:00 current -> releases/v2
";
        let entries = parse_ls_output(ls);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["..", "current", "report  final.txt"]);
    }

    #[test]
    fn parse_ls_output_handles_devices_groups_with_spaces_leading_spaces_and_dir_links() {
        let ls = "\
-rw-r--r-- 1 u g 5 Oct 23 12:00  leading.txt
crw-rw-rw- 1 root root 1, 3 Oct 23 12:00 null
-rw-r--r-- 1 u domain users 5 Oct 23 12:00 ad.txt
lrwxrwxrwx 1 u g 5 Oct 23 12:00 a -> b -> target
drwxr-xr-x 1 u g 5 Oct 23 12:00 dir
lrwxrwxrwx 1 u g 5 Oct 23 12:00 linkdir -> dir
";
        let entries = parse_ls_output(ls);
        let find = |n: &str| entries.iter().find(|e| e.name == n).unwrap();
        assert_eq!(find(" leading.txt").size, 5);
        assert_eq!(find("null").size, 0);
        assert_eq!(find("ad.txt").size, 5);
        assert!(!find("a").is_dir);
        assert!(find("dir").is_dir);
        assert!(find("linkdir").is_dir);
    }

    #[test]
    fn a_failed_transfer_or_listing_is_shown() {
        // Port 1 on this computer refuses at once.
        let mut b = SftpBrowser::new("127.0.0.1".into(), 1, "nobody".into(), None);
        b.entries = parse_ls_output("-rw-r--r-- 1 u g 5 Oct 23 12:00 old.txt");
        assert_eq!(b.entries.len(), 1);
        let got = b.download_file("old.txt", Path::new("/nonexistent/old.txt"));
        b.report("Download of old.txt", got);
        let message = b.status_message.clone().unwrap();
        assert!(message.starts_with("Download of old.txt failed: "), "{message}");
        b.refresh();
        assert!(b.entries.is_empty() && !b.is_loading);
        assert!(b.status_message.unwrap().contains("Failed to list"));
    }

    #[test]
    fn sftp_batch_quoting_protects_metacharacters_and_rejects_newlines() {
        let cmd = build_sftp_transfer_command("get", "/home/$(touch /tmp/pwn)*\"?.txt", "/tmp/out.txt")
            .unwrap();
        assert_eq!(cmd, "get \"/home/$(touch /tmp/pwn)*\\\"?.txt\" \"/tmp/out.txt\"\n");
        assert!(build_sftp_transfer_command("get", "/home/a\n!id", "/tmp/b").is_err());
    }
}
