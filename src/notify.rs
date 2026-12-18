//! One-shot delivery of plain-text and MarkdownV2 finance summaries.

use std::{path::Path, time::Duration};

use anyhow::{Result, anyhow, ensure};
use reqwest::{blocking::Client, redirect, retry};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    bot_token: String,
    chat_id: String,
}

/// Telegram MarkdownV2 with literal input and explicit formatting.
#[derive(Debug, Default)]
pub struct Markdown(String);

impl Markdown {
    /// Append literal text, escaping Telegram's MarkdownV2 metacharacters.
    pub fn text(&mut self, text: &str) {
        for ch in text.chars() {
            if r"\_*[]()~`>#+-=|{}.!".contains(ch) {
                self.0.push('\\');
            }
            self.0.push(ch);
        }
    }

    /// Append bold literal text. Leave whitespace-only spans unformatted.
    pub fn bold(&mut self, text: &str) {
        if text.trim().is_empty() {
            return self.text(text);
        }
        self.0.push('*');
        self.text(text);
        self.0.push('*');
    }

    /// Return the encoded message, including formatting and escapes.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

enum Message<'a> {
    Plain(&'a str),
    Markdown(&'a Markdown),
}

/// Send one nonblank summary (up to 4096 characters) to the configured Telegram chat.
/// The private JSON file contains `bot_token` and `chat_id` as strings. A timeout can
/// mean a message was delivered, so callers should check the chat before retrying.
pub fn send(credentials_file: &Path, summary: &str) -> Result<()> {
    deliver(credentials_file, Message::Plain(summary), post)
}

/// Send a formatted summary with the same delivery rules as [`send`].
/// The 4096-character limit includes formatting and escapes.
pub fn send_markdown(credentials_file: &Path, message: &Markdown) -> Result<()> {
    deliver(credentials_file, Message::Markdown(message), post)
}

fn post(url: &str, body: &Value) -> Result<(u16, Value)> {
    let client = Client::builder()
        .redirect(redirect::Policy::none())
        .retry(retry::never())
        .timeout(Duration::from_secs(10))
        .build()?;
    let response = client.post(url).json(body).send()?;
    Ok((response.status().as_u16(), response.json()?))
}

fn deliver(
    path: &Path,
    message: Message<'_>,
    post: impl FnOnce(&str, &Value) -> Result<(u16, Value)>,
) -> Result<()> {
    let text = match message {
        Message::Plain(text) => text,
        Message::Markdown(message) => message.as_str(),
    };
    ensure!(
        !text.trim().is_empty() && text.chars().count() <= 4096,
        "Telegram summary must contain 1 to 4096 characters"
    );
    let bytes = std::fs::read(path).map_err(|_| anyhow!("could not read Telegram credentials"))?;
    let creds: Credentials =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid Telegram credentials file"))?;
    let token_ok = creds.bot_token.split_once(':').is_some_and(|(id, key)| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    });
    let chat_ok = creds.chat_id.parse::<i64>().is_ok_and(|n| n != 0)
        || creds.chat_id.strip_prefix('@').is_some_and(|name| {
            !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        });
    ensure!(token_ok && chat_ok, "invalid Telegram bot token or chat ID");
    let url = format!(
        "https://api.telegram.org/bot{}/sendMessage",
        creds.bot_token
    );
    let mut body = json!({
        "chat_id": creds.chat_id,
        "text": text,
        "link_preview_options": {"is_disabled": true}
    });
    if matches!(message, Message::Markdown(_)) {
        body["parse_mode"] = json!("MarkdownV2");
    }
    // reqwest errors may contain the bot token in the URL
    let (status, response) = post(&url, &body)
        .map_err(|_| anyhow!("Telegram delivery uncertain, check the chat before retrying"))?;
    ensure!(
        (200..300).contains(&status) && response["ok"] == true,
        "Telegram did not confirm delivery (HTTP {status})"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn credentials() -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let data = serde_json::json!({"bot_token":"101:FAKE_ABC-9","chat_id":"-987654"});
        write!(file, "{data}").unwrap();
        file
    }

    fn fake_telegram(
        url: &str,
        body: &serde_json::Value,
    ) -> anyhow::Result<(u16, serde_json::Value)> {
        assert_eq!(
            url,
            "https://api.telegram.org/bot101:FAKE_ABC-9/sendMessage"
        );
        assert_eq!(body["chat_id"], "-987654");
        assert_eq!(body["text"], "€12 <b>literal</b> *text*");
        assert!(body.get("parse_mode").is_none());
        assert_eq!(body["link_preview_options"]["is_disabled"], true);
        Ok((200, serde_json::json!({"ok":true})))
    }

    #[test]
    fn sends_plain_text_to_configured_chat() {
        deliver(
            credentials().path(),
            Message::Plain("€12 <b>literal</b> *text*"),
            fake_telegram,
        )
        .unwrap();
    }

    #[test]
    fn escapes_markdown_for_plain_and_bold_text() {
        let literal = r"\_*[]()~`>#+-=|{}.!";
        let escaped = r"\\\_\*\[\]\(\)\~\`\>\#\+\-\=\|\{\}\.\!";
        let mut message = Markdown::default();
        message.text(literal);
        message.bold("");
        message.text("\n");
        message.bold(literal);
        assert_eq!(message.as_str(), format!("{escaped}\n*{escaped}*"));
    }

    #[test]
    fn sends_markdown_v2_without_interpreting_literal_input() {
        let mut message = Markdown::default();
        message.bold("Solde *été*");
        message.text("\n€12.34 [link](url)");
        deliver(
            credentials().path(),
            Message::Markdown(&message),
            |_, body| {
                assert_eq!(body["chat_id"], "-987654");
                assert_eq!(body["parse_mode"], "MarkdownV2");
                assert_eq!(
                    body["text"],
                    "*Solde \\*été\\**\n€12\\.34 \\[link\\]\\(url\\)"
                );
                assert_eq!(body["link_preview_options"]["is_disabled"], true);
                Ok((200, json!({"ok": true})))
            },
        )
        .unwrap();
    }

    #[test]
    fn rejects_empty_or_oversized_text_and_bad_config_before_send() {
        fn unexpected_http(_: &str, _: &Value) -> Result<(u16, Value)> {
            panic!("unexpected HTTP")
        }

        let file = credentials();
        for input in ["", "  ", &"x".repeat(4097)] {
            assert!(deliver(file.path(), Message::Plain(input), unexpected_http).is_err());
        }
        for input in ["", "  ", &"!".repeat(2048)] {
            let mut message = Markdown::default();
            message.bold(input);
            assert!(deliver(file.path(), Message::Markdown(&message), unexpected_http).is_err());
        }
        let max = "€".repeat(4096);
        deliver(file.path(), Message::Plain(&max), |_, _| {
            Ok((200, serde_json::json!({"ok":true})))
        })
        .unwrap();
        for (token, chat) in [
            ("101:FAKE/endpoint", "10"),
            ("101:FAKE", ""),
            ("101:FAKE", "bad chat"),
        ] {
            std::fs::write(
                file.path(),
                serde_json::json!({"bot_token":token,"chat_id":chat}).to_string(),
            )
            .unwrap();
            let err = deliver(file.path(), Message::Plain("message"), unexpected_http).unwrap_err();
            assert!(!format!("{err:#}").contains("FAKE"));
        }
    }

    #[test]
    fn suppresses_credentials_and_message_in_delivery_errors() {
        let file = credentials();
        for response in [
            Ok((429, serde_json::json!({"description":"FAKE"}))),
            Ok((302, serde_json::json!({"ok":true}))),
            Ok((200, serde_json::json!({"ok":false,"description":"FAKE"}))),
            Ok((200, serde_json::json!({}))),
            Err(anyhow::anyhow!("transport failed at /bot101:FAKE_ABC-9/")),
        ] {
            let error =
                deliver(file.path(), Message::Plain("private"), |_, _| response).unwrap_err();
            let report = format!("{error:#}");
            for secret in ["FAKE", "987654", "private"] {
                assert!(!report.contains(secret));
            }
        }
    }
}
