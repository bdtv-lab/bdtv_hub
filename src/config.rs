pub mod check;
pub mod node;
pub mod qq;

use std::{fs, path::Path};

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::config::{check::WardenConfig, node::NodeConfig, qq::QqConfig};

const CONFIG_FILE: &str = "config.yaml";

#[derive(Deserialize, Debug, Clone)]
pub struct AppConfig {
    /// 服务监听地址
    pub listen: String,

    pub qq: Option<QqConfig>,

    pub node: NodeConfig,

    pub check: WardenConfig,
}

pub fn load_conf() -> Result<AppConfig> {
    if !Path::new(CONFIG_FILE).is_file() {
        bail!("missing {}", CONFIG_FILE);
    }

    let file = fs::File::open(CONFIG_FILE)?;
    let config: AppConfig = serde_norway::from_reader(file)?;
    validate_conf(&config)?;

    Ok(config)
}

pub fn validate_conf(config: &AppConfig) -> Result<()> {
    if config.check.interval == 0 {
        bail!("check.interval must be greater than 0");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{check::WardenConfig, node::NodeConfig, node::chat::ChatConfig};

    fn sample_config(interval: u64) -> AppConfig {
        AppConfig {
            listen: "127.0.0.1:7497".to_string(),
            qq: None,
            node: NodeConfig {
                chat: ChatConfig {
                    ignored_regex: vec![],
                },
            },
            check: WardenConfig {
                interval,
                timeout: 30,
            },
        }
    }

    #[test]
    fn rejects_zero_check_interval() {
        assert!(validate_conf(&sample_config(0)).is_err());
        assert!(validate_conf(&sample_config(1)).is_ok());
    }
}
