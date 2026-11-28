use std::env;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub presets: [i32; 4],
    pub max_stack: i32,
    pub recomp_dir: PathBuf,
    pub web_port: u16,
}

impl Default for AppConfig {
    fn default() -> Self {
        let default_recomp = env::var("HOME")
            .map(|h| PathBuf::from(h).join("Games").join("totk-recomp"))
            .unwrap_or_else(|_| PathBuf::from("."));
        Self {
            presets: [5, 10, 20, 50],
            max_stack: 999,
            recomp_dir: default_recomp,
            web_port: 7070,
        }
    }
}

pub fn config_path() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return Some(PathBuf::from(xdg).join("totk-qol").join("config.toml"));
        }
    }
    env::var("HOME").ok().map(|h| {
        PathBuf::from(h)
            .join(".config")
            .join("totk-qol")
            .join("config.toml")
    })
}

/// Load `~/.config/totk-qol/config.toml` if present, otherwise create default config.
pub fn load_or_init_config() -> AppConfig {
    let mut cfg = AppConfig::default();
    let Some(path) = config_path() else {
        return cfg;
    };

    if !path.exists() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let default_toml = format!(
            "# TotK QoL Configuration\n\
             presets = [5, 10, 20, 50]\n\
             max_stack = 999\n\
             recomp_dir = \"{}\"\n\
             web_port = 7070\n",
            cfg.recomp_dir.display()
        );
        let _ = fs::write(&path, default_toml);
        return cfg;
    }

    let Ok(text) = fs::read_to_string(&path) else {
        return cfg;
    };

    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "max_stack" => {
                if let Ok(n) = val.parse::<i32>() {
                    if (1..=999).contains(&n) {
                        cfg.max_stack = n;
                    }
                }
            }
            "web_port" => {
                if let Ok(p) = val.parse::<u16>() {
                    if p >= 1024 {
                        cfg.web_port = p;
                    }
                }
            }
            "recomp_dir" => {
                let s = val.trim_matches('"').trim_matches('\'');
                if !s.is_empty() {
                    cfg.recomp_dir = PathBuf::from(s);
                }
            }
            "presets" => {
                let inner = val.trim_start_matches('[').trim_end_matches(']');
                let nums: Vec<i32> = inner
                    .split(',')
                    .filter_map(|s| s.trim().parse::<i32>().ok())
                    .filter(|&n| n > 0 && n <= 999)
                    .collect();
                if nums.len() >= 4 {
                    cfg.presets = [nums[0], nums[1], nums[2], nums[3]];
                }
            }
            _ => {}
        }
    }

    cfg
}
