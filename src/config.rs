//! The TOML configuration shared by the import and budget processes.

use crate::{Snapshot, budget::Budget, enable, pluggy, sheets};
use anyhow::{Context, Result, anyhow, ensure};
use chrono::NaiveDate;
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Paths are resolved relative to the configuration file when it is loaded.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub database: PathBuf,
    /// Require explicit decisions for automated ledger writes.
    #[serde(default)]
    pub require_agent: bool,
    pub fixture_file: Option<PathBuf>,
    pub enable: Option<enable::Config>,
    pub pluggy: Option<pluggy::Config>,
    pub sheets: Option<sheets::Config>,
    pub telegram_file: Option<PathBuf>,
    pub stipend_label: Option<String>,
    pub planning_end: Option<NaiveDate>,
    #[serde(default)]
    pub budget: Budget,
}

fn resolve(path: &mut PathBuf, base: &Path) {
    if path.is_relative() {
        *path = base.join(&*path);
    }
}

/// Locate a parse error without echoing the offending value, which can be a secret.
fn describe(text: &str, error: &toml::de::Error) -> String {
    match error.span().and_then(|span| text.get(..span.start)) {
        Some(before) => {
            let line = before.matches('\n').count() + 1;
            let column = before
                .rsplit_once('\n')
                .map_or(before, |(_, tail)| tail)
                .chars()
                .count()
                + 1;
            format!("invalid Finance TOML at line {line}, column {column}, check keys and types")
        }
        None => "invalid Finance TOML, check keys and types".into(),
    }
}

impl Settings {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).context("cannot read Finance config")?;
        let mut settings: Self = toml::from_str(&text).map_err(|e| anyhow!(describe(&text, &e)))?;
        let base = path.parent().context("missing config directory")?;
        ensure!(
            settings.fixture_file.is_none()
                || (settings.enable.is_none() && settings.pluggy.is_none()),
            "fixtures cannot be combined with online providers"
        );
        resolve(&mut settings.database, base);
        for file in [&mut settings.fixture_file, &mut settings.telegram_file]
            .into_iter()
            .flatten()
        {
            resolve(file, base);
        }
        if let Some(s) = &mut settings.sheets {
            resolve(&mut s.url_file, base);
        }
        if let Some(e) = &mut settings.enable {
            resolve(&mut e.key_file, base);
        }
        if let Some(p) = &mut settings.pluggy {
            resolve(&mut p.credentials_file, base);
        }
        Ok(settings)
    }

    pub fn sheets(&self) -> Result<&sheets::Config> {
        self.sheets
            .as_ref()
            .context("missing [sheets] configuration")
    }

    /// Read every configured provider, failing as a whole if one fails.
    pub fn fetch(&self, since: NaiveDate) -> Result<Vec<(&'static str, Snapshot)>> {
        let mut sources = Vec::new();
        if let Some(path) = &self.fixture_file {
            let fixture = serde_json::from_slice(&fs::read(path)?).context("invalid fixture")?;
            sources.push(("fixture", fixture));
        }
        if let Some(e) = &self.enable {
            sources.push(("enable", enable::fetch(e, since)?));
        }
        if let Some(p) = &self.pluggy {
            sources.push(("pluggy", pluggy::fetch(p, since)?));
        }
        ensure!(!sources.is_empty(), "no providers configured");
        Ok(sources)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_paths_against_the_config_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("finance.toml");
        fs::write(
            &path,
            "database = 'book.sqlite'\ntelegram_file = '/abs/telegram.json'\n\
             [sheets]\naccount = 'a@example.org'\nurl_file = 'url'\n\
             [pluggy]\ncredentials_file = 'pluggy.json'\n",
        )?;
        let settings = Settings::load(&path)?;
        assert_eq!(settings.database, dir.path().join("book.sqlite"));
        assert_eq!(
            settings.telegram_file.as_deref(),
            Some(Path::new("/abs/telegram.json"))
        );
        assert_eq!(settings.sheets()?.url_file, dir.path().join("url"));
        assert_eq!(
            settings.pluggy.unwrap().credentials_file,
            dir.path().join("pluggy.json")
        );
        Ok(())
    }

    #[test]
    fn error_columns_count_characters_in_accented_keys() {
        let text = "database = 'book.sqlite'\n[budget]\ncash = { \"café\" = 'secret' }";
        let error = toml::from_str::<Settings>(text).err().unwrap();
        let message = describe(text, &error);
        assert!(message.contains("line 3, column 19,"), "{message}");
        assert!(!message.contains("secret"));
    }

    #[test]
    fn locates_errors_without_echoing_values() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("finance.toml");
        fs::write(
            &path,
            "database = 'book.sqlite'\n[budget]\ncash = { EUR = 'secret-value' }\n",
        )?;
        let error = Settings::load(&path).err().context("expected an error")?;
        let message = format!("{error:#}");
        assert!(message.contains("line 3"), "{message}");
        assert!(!message.contains("secret-value"), "{message}");
        Ok(())
    }
}
