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
}
