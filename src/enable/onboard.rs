use anyhow::{Context, Result, ensure};
use reqwest::Url;
use std::fs::File;
use std::io::Read;

struct Pending {
    state: String,
    redirect: Url,
}

impl Pending {
    fn new(redirect: &str) -> Result<Self> {
        let redirect = Url::parse(redirect).context("invalid registered callback")?;
        ensure!(
            redirect.fragment().is_none() && redirect.query().is_none(),
            "register a callback without query or fragment"
        );
        let mut bytes = [0u8; 32];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let state = bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .concat();
        Ok(Self { state, redirect })
    }

    fn validate(self, input: &str) -> Result<String> {
        let mut url = Url::parse(input.trim()).context("invalid callback")?;
        let mut code = None;
        let mut state = None;
        for (k, v) in url.query_pairs() {
            match k.as_ref() {
                "error" => anyhow::bail!("authorization denied"),
                "code" => ensure!(code.replace(v.into_owned()).is_none(), "repeated code"),
                "state" => ensure!(state.replace(v.into_owned()).is_none(), "repeated state"),
                _ => (),
            }
        }
        url.set_query(None);
        ensure!(url == self.redirect, "unexpected authorization callback");
        ensure!(
            state.as_ref() == Some(&self.state),
            "unexpected authorization state"
        );
        code.filter(|s| !s.trim().is_empty())
            .context("missing authorization code")
    }
}

use std::path::Path;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

fn complete(
    redirect: &str,
    path: &Path,
    request: impl FnOnce(&str) -> Result<String>,
    exchange: impl FnOnce(&str) -> Result<String>,
) -> Result<()> {
    ensure!(!path.try_exists()?, "session output already exists");
    let pending = Pending::new(redirect)?;
    let input = request(&pending.state)?;
    let code = pending.validate(&input)?;
    let mut out = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .context("cannot create private session file")?;
    let session = exchange(&code)?;
    writeln!(out, "{session}")?;
    out.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const CALLBACK: &str = "https://example.test/finish";
    #[test]
    fn one_time_state_and_single_code() {
        let first = Pending::new(CALLBACK).unwrap();
        let other = Pending::new(CALLBACK).unwrap();
        assert_eq!(first.state.len(), 64);
        assert_ne!(first.state, other.state);
        let full = format!("{CALLBACK}?state={}&code=abc%2Bdef", first.state);
        assert_eq!(first.validate(&full).unwrap(), "abc+def");
        assert!(other.validate(&full).is_err());
    }

    #[test]
    fn reject_origin_or_path_changes_ambiguity_and_denial() {
        for callback in [
            "https://other.test/finish?state=STATE&code=secret",
            "http://example.test/finish?state=STATE&code=secret",
            "https://example.test:444/finish?state=STATE&code=secret",
            "https://example.test/other?state=STATE&code=secret",
            "https://example.test/finish?state=STATE&code=secret&code=duplicate",
            "https://example.test/finish?state=STATE&code=secret&state=duplicate",
            "https://example.test/finish?state=STATE&code=secret&error=denied",
            "https://example.test/finish?state=STATE&code=",
            "https://example.test/finish?code=secret",
        ] {
            let pending = Pending::new(CALLBACK).unwrap();
            let input = callback.replace("STATE", &pending.state);
            let error = pending.validate(&input).unwrap_err();
            assert!(!format!("{error:#}").contains("secret"));
        }
    }

    #[test]
    fn exclusive_owner_only_file_and_no_exchange_on_bad_state() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("session");
        complete(
            CALLBACK,
            &file,
            |state| Ok(format!("{CALLBACK}?state={state}&code=abc")),
            |code| {
                assert_eq!(code, "abc");
                Ok("id-123".into())
            },
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), "id-123");
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            complete(
                CALLBACK,
                &file,
                |_| panic!("file exists"),
                |_| panic!("file exists")
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), "id-123");
        let other = temp.path().join("other");
        assert!(
            complete(
                CALLBACK,
                &other,
                |_| Ok(format!("{CALLBACK}?state=foreign&code=abc")),
                |_| panic!("bad state")
            )
            .is_err()
        );
        assert!(!other.exists());
    }
    #[test]
    fn concurrent_output_cannot_be_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("session");
        let result = complete(
            CALLBACK,
            &file,
            |state| {
                std::fs::write(&file, b"new")?;
                Ok(format!("{CALLBACK}?state={state}&code=abc"))
            },
            |_| panic!("destination no longer available"),
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(file).unwrap(), "new");
    }
}
