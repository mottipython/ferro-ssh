use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthMethod {
    Password,
    KeyFile,
    Agent,
}

impl Default for AuthMethod {
    fn default() -> Self {
        Self::Password
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelConfig {
    pub name: String,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_method: AuthMethod,
    pub key_path: Option<PathBuf>,
    pub group: String,
    pub badge_color: [u8; 3],
    pub notes: String,
    pub tunnels: Vec<TunnelConfig>,
    pub last_connected: Option<String>,
}

impl Default for ConnectionProfile {
    fn default() -> Self {
        Self {
            id: uuid_simple(),
            name: "New Connection".to_string(),
            host: "127.0.0.1".to_string(),
            port: 22,
            username: "user".to_string(),
            auth_method: AuthMethod::Password,
            key_path: None,
            group: "General".to_string(),
            badge_color: [52, 152, 219], // Default soft blue
            notes: String::new(),
            tunnels: Vec::new(),
            last_connected: None,
        }
    }
}

pub struct ProfileStore {
    config_path: PathBuf,
    pub profiles: Vec<ConnectionProfile>,
    pub load_error: Option<String>,
}

impl ProfileStore {
    pub fn config_file_path() -> PathBuf {
        BaseDirs::new()
            .map(|b| b.config_dir().join("ferro-ssh").join("profiles.json"))
            .unwrap_or_else(|| PathBuf::from("profiles.json"))
    }

    pub fn load() -> Self {
        Self::load_from_path(Self::config_file_path())
    }

    pub fn load_from_path(path: PathBuf) -> Self {
        let mut load_error = None;
        let profiles = if path.exists() {
            match fs::read_to_string(&path) {
                Ok(content) => match serde_json::from_str(&content) {
                    Ok(parsed) => parsed,
                    Err(e) => {
                        load_error = Some(format!("Failed to parse {}: {}", path.display(), e));
                        Self::default_profiles()
                    }
                },
                Err(e) => {
                    load_error = Some(format!("Failed to read {}: {}", path.display(), e));
                    Self::default_profiles()
                }
            }
        } else {
            Self::default_profiles()
        };

        Self {
            config_path: path,
            profiles,
            load_error,
        }
    }

    pub fn save(&self) -> Result<(), std::io::Error> {
        if let Some(err) = &self.load_error {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Refusing to overwrite unreadable profiles: {}", err),
            ));
        }
        if let Some(parent) = self.config_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&self.profiles)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        let tmp = self.config_path.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, &self.config_path)
    }

    fn default_profiles() -> Vec<ConnectionProfile> {
        Vec::new()
    }

    pub fn add_or_update(&mut self, profile: ConnectionProfile) {
        if let Some(existing) = self.profiles.iter_mut().find(|p| p.id == profile.id) {
            *existing = profile;
        } else {
            self.profiles.push(profile);
        }
        let _ = self.save();
    }

    pub fn delete(&mut self, id: &str) {
        self.profiles.retain(|p| p.id != id);
        let _ = self.save();
    }
}

/// Discovers existing SSH keys in ~/.ssh/
pub fn discover_ssh_keys() -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Some(base) = BaseDirs::new() {
        let ssh_dir = base.home_dir().join(".ssh");
        if ssh_dir.exists() {
            let candidate_names = [
                "id_ed25519",
                "id_rsa",
                "id_ecdsa",
                "id_dsa",
                "id_ed25519_sk",
                "id_ecdsa_sk",
            ];
            for name in candidate_names {
                let candidate = ssh_dir.join(name);
                if candidate.exists() && candidate.is_file() {
                    found.push(candidate);
                }
            }
        }
    }
    found
}

fn uuid_simple() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("{:x}", now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_profiles_are_not_overwritten_on_save() {
        let dir = std::env::temp_dir().join(format!("ferro_prof_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("profiles.json");
        let good = vec![ConnectionProfile {
            id: "id0".into(),
            name: "server0".into(),
            ..Default::default()
        }];
        let json = serde_json::to_string_pretty(&good).unwrap();
        fs::write(&path, &json[..json.len() - 1]).unwrap();

        let mut store = ProfileStore::load_from_path(path.clone());
        assert!(store.load_error.is_some());
        assert!(store.profiles.is_empty());
        store.add_or_update(ConnectionProfile {
            id: "new".into(),
            name: "new".into(),
            ..Default::default()
        });
        let after = fs::read_to_string(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(after.contains("server0"));
    }
}
