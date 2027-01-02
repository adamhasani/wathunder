//! Message translation, WeChat style: the reader asks, the translation
//! lands under the original words in the same bubble.
//!
//! No key and no account: the text goes to Google Translate's public
//! endpoint first, and to MyMemory when Google refuses (rate limits hit
//! shared addresses first). Both are free and both see the text that is
//! translated — that is said where the target language is chosen, and
//! nothing is sent until the reader picks Translate on a message.
//! Results are cached in the encrypted archive, so a message is only
//! ever sent out once per target language.

use std::time::Duration;

/// Languages the reader can translate into, as (code, own name). The
/// first is the default.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("id", "Bahasa Indonesia"),
    ("en", "English"),
    ("ms", "Bahasa Melayu"),
    ("zh-CN", "中文 (简体)"),
    ("zh-TW", "中文 (繁體)"),
    ("ja", "日本語"),
    ("ko", "한국어"),
    ("ar", "العربية"),
    ("th", "ไทย"),
    ("vi", "Tiếng Việt"),
    ("hi", "हिन्दी"),
    ("es", "Español"),
    ("fr", "Français"),
    ("de", "Deutsch"),
    ("pt", "Português"),
    ("ru", "Русский"),
    ("tr", "Türkçe"),
    ("nl", "Nederlands"),
    ("it", "Italiano"),
    ("jv", "Basa Jawa"),
    ("su", "Basa Sunda"),
];

/// The default target language.
pub const DEFAULT_TARGET: &str = "id";

/// The default language the composer's translate button turns a draft into.
pub const COMPOSER_DEFAULT_TARGET: &str = "en";

/// One translation: the words, and the language they came from when the
/// service named it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Translated {
    pub text: String,
    pub source: Option<String>,
}

/// Where a message's translation stands, for the bubble.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Translation {
    /// Asked for, not answered yet.
    Pending,
    /// Under the original words.
    Done(Translated),
    /// The services refused or could not be reached; asking again may work.
    Failed,
}

const TIMEOUT: Duration = Duration::from_secs(15);

/// Percent-encodes a query value (reqwest's `query` feature is off).
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
/// Longer messages are cut: the free endpoints refuse very long queries,
/// and a bubble translation is for reading, not archiving.
const MAX_CHARS: usize = 4000;

fn client() -> Option<reqwest::Client> {
    crate::proxy::https_ready();
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("WAThunder/", env!("CARGO_PKG_VERSION")))
        .timeout(TIMEOUT)
        .no_proxy();
    if let Some(proxy) = crate::proxy::from_settings()
        .map(|proxy| proxy.url().to_owned())
        .or_else(|| crate::proxy::from_env("translate.googleapis.com").map(|p| p.url().to_owned()))
    {
        let proxy = proxy
            .strip_prefix("socks5://")
            .map(|rest| format!("socks5h://{rest}"))
            .unwrap_or(proxy);
        builder = builder.proxy(reqwest::Proxy::all(proxy).ok()?);
    }
    builder.build().ok()
}

/// Translate `text` into `target`, detecting the source language.
/// `None` when both services refuse or cannot be reached.
pub async fn translate(text: &str, target: &str) -> Option<Translated> {
    let text: String = text.chars().take(MAX_CHARS).collect();
    if text.trim().is_empty() {
        return None;
    }
    let client = client()?;
    if let Some(done) = google(&client, &text, target).await {
        return Some(done);
    }
    mymemory(&client, &text, target).await
}

/// Google Translate's public endpoint, the one its own web page uses
/// without a key. Answers `[[["words","original",…],…],…,"en",…]`.
async fn google(client: &reqwest::Client, text: &str, target: &str) -> Option<Translated> {
    let url = format!(
        "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={}&dt=t&q={}",
        encode(target),
        encode(text)
    );
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: serde_json::Value = serde_json::from_str(&response.text().await.ok()?).ok()?;
    parse_google(&body)
}

fn parse_google(body: &serde_json::Value) -> Option<Translated> {
    let rows = body.get(0)?.as_array()?;
    let mut text = String::new();
    for row in rows {
        if let Some(words) = row.get(0).and_then(|words| words.as_str()) {
            text.push_str(words);
        }
    }
    if text.trim().is_empty() {
        return None;
    }
    Some(Translated {
        text,
        source: body
            .get(2)
            .and_then(|source| source.as_str())
            .map(str::to_owned),
    })
}

/// MyMemory, free without a key up to a daily allowance per address.
/// Its memory is shared, so it is only the fallback.
async fn mymemory(client: &reqwest::Client, text: &str, target: &str) -> Option<Translated> {
    // MyMemory wants a named source; autodetect is its spelling.
    let url = format!(
        "https://api.mymemory.translated.net/get?q={}&langpair=autodetect%7C{}",
        encode(text),
        encode(target)
    );
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: serde_json::Value = serde_json::from_str(&response.text().await.ok()?).ok()?;
    parse_mymemory(&body)
}

fn parse_mymemory(body: &serde_json::Value) -> Option<Translated> {
    if body.get("quotaFinished").and_then(|done| done.as_bool()) == Some(true) {
        return None;
    }
    let text = body.get("responseData")?.get("translatedText")?.as_str()?;
    // The quota warning arrives dressed as a translation.
    if text.trim().is_empty() || text.contains("MYMEMORY WARNING") || text.contains("INVALID") {
        return None;
    }
    Some(Translated {
        text: text.to_owned(),
        source: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_rows_join_and_name_the_source() {
        let body = serde_json::json!([[["halo dunia", "hello world", null]], null, "en"]);
        let done = parse_google(&body).unwrap();
        assert_eq!(done.text, "halo dunia");
        assert_eq!(done.source.as_deref(), Some("en"));
    }

    #[test]
    fn mymemory_quota_warning_is_not_a_translation() {
        let body = serde_json::json!({
            "responseData": {"translatedText": "MYMEMORY WARNING: YOU USED ALL AVAILABLE FREE TRANSLATIONS FOR TODAY"},
            "quotaFinished": null
        });
        assert!(parse_mymemory(&body).is_none());
        let body = serde_json::json!({
            "responseData": {"translatedText": "halo dunia"},
            "quotaFinished": false
        });
        assert_eq!(parse_mymemory(&body).unwrap().text, "halo dunia");
    }
}
