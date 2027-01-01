//! Reading web pages and searching the web.

use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::header::{self, HeaderMap, HeaderValue};
use serde_json::{Value, json};
use std::time::Duration;

use crate::tools::Tool;
use crate::tools::output::fit;

const TIMEOUT: Duration = Duration::from_secs(15);
/// Only the start of a larger page is read. The model sees far less than this.
const MAX_PAGE_BYTES: usize = 5 * 1024 * 1024;
const MAX_RESULTS: usize = 8;

/// The text of a response, up to [`MAX_PAGE_BYTES`].
async fn text_of(mut response: reqwest::Response) -> Result<String> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() >= MAX_PAGE_BYTES {
            body.truncate(MAX_PAGE_BYTES);
            break;
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

pub struct WebFetchTool {
    client: reqwest::Client,
}

impl WebFetchTool {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent(concat!("helix/", env!("CARGO_PKG_VERSION")))
            .timeout(TIMEOUT)
            .build()
            .expect("valid client options");
        Self { client }
    }
}

impl Default for WebFetchTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }
    fn description(&self) -> &str {
        "Fetch a URL and return its plain-text content. Useful for reading documentation, APIs, or web pages."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "The URL to fetch" }
            },
            "required": ["url"]
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let url = args["url"].as_str().context("'url' is required")?;
        let request = self.client.get(url).send().await;
        let response = request.with_context(|| format!("Request failed for '{url}'"))?;
        let status = response.status();
        let body = text_of(response).await?;
        if !status.is_success() {
            return Ok(format!("HTTP {status} for {url}\n{}", fit(body, "BODY")));
        }
        Ok(fit(strip_html_tags(&body), "PAGE"))
    }
}

pub struct WebSearchTool {
    client: reqwest::Client,
}

impl WebSearchTool {
    pub fn new() -> Self {
        // The search page answers only what looks like a browser.
        let headers = HeaderMap::from_iter([
            (
                header::USER_AGENT,
                HeaderValue::from_static(
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
                ),
            ),
            (
                header::ACCEPT,
                HeaderValue::from_static(
                    "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
                ),
            ),
            (
                header::ACCEPT_LANGUAGE,
                HeaderValue::from_static("en-US,en;q=0.9"),
            ),
            (
                header::REFERER,
                HeaderValue::from_static("https://duckduckgo.com/"),
            ),
        ]);
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(TIMEOUT)
            .build()
            .expect("valid client options");
        Self { client }
    }
}

impl Default for WebSearchTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }
    fn description(&self) -> &str {
        "Search the web using DuckDuckGo for queries, news, or general information. Returns search result snippets and URLs."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "The search query" }
            },
            "required": ["query"]
        })
    }

    async fn call(&self, args: Value) -> Result<String> {
        let query = args["query"].as_str().context("'query' is required")?;
        let request = self
            .client
            .post("https://html.duckduckgo.com/html/")
            .form(&[("q", query)])
            .send()
            .await;
        let response = request.with_context(|| format!("Search request failed for '{query}'"))?;
        let status = response.status();
        if !status.is_success() {
            return Ok(format!(
                "HTTP {status} when searching the web for '{query}'"
            ));
        }
        let results = search_results(&text_of(response).await?);
        if results.is_empty() {
            return Ok(format!(
                "No search results found for '{query}'. Try modifying the query."
            ));
        }
        Ok(results.join("\n---\n"))
    }
}

/// Title, address and excerpt of each result on a DuckDuckGo result page.
fn search_results(page: &str) -> Vec<String> {
    page.split("result__body")
        .skip(1)
        .filter_map(|result| {
            let (_, link) = result.split_once("result__title")?;
            let (_, link) = link.split_once("href=\"")?;
            let (address, rest) = link.split_once('"')?;
            let (title, rest) = rest.split_once('>')?.1.split_once("</a>")?;
            let (_, excerpt) = rest.split_once("result__snippet")?;
            let (excerpt, _) = excerpt.split_once('>')?.1.split_once("</a>")?;
            let (title, excerpt) = (strip_html_tags(title), strip_html_tags(excerpt));
            if title.is_empty() || excerpt.is_empty() {
                return None;
            }
            // Links go through a redirect that holds the real address.
            let address = match address.split_once("uddg=") {
                Some((_, target)) => percent_decode(target.split('&').next().unwrap_or("")),
                None => address.to_string(),
            };
            Some(format!(
                "Title: {title}\nURL: {address}\nSnippet: {excerpt}\n"
            ))
        })
        .take(MAX_RESULTS)
        .collect()
}

fn percent_decode(text: &str) -> String {
    let mut decoded = Vec::with_capacity(text.len());
    let mut bytes = text.as_bytes().iter();
    while let Some(&byte) = bytes.next() {
        let hex = bytes.as_slice().get(..2).filter(|_| byte == b'%');
        let code = hex
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        decoded.push(match code {
            Some(code) => {
                bytes.nth(1);
                code
            }
            None if byte == b'+' => b' ',
            None => byte,
        });
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut chars = html.chars().peekable();

    let mut in_script = false;
    let mut in_style = false;
    let mut tag_buffer = String::new();

    while let Some(c) = chars.next() {
        if c == '<' {
            tag_buffer.clear();
            let mut is_closing = false;
            if let Some(&'/') = chars.peek() {
                is_closing = true;
                chars.next();
            }
            while let Some(&tc) = chars.peek() {
                if tc == '>' || tc.is_whitespace() {
                    break;
                }
                tag_buffer.push(tc.to_ascii_lowercase());
                chars.next();
            }
            for tc in chars.by_ref() {
                if tc == '>' {
                    break;
                }
            }

            let mut added_block = false;
            if is_closing {
                if tag_buffer == "script" {
                    in_script = false;
                } else if tag_buffer == "style" {
                    in_style = false;
                } else if matches!(
                    tag_buffer.as_str(),
                    "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "tr" | "li"
                ) {
                    out.push('\n');
                    added_block = true;
                }
            } else if tag_buffer == "script" {
                in_script = true;
            } else if tag_buffer == "style" {
                in_style = true;
            } else if tag_buffer == "br"
                || matches!(
                    tag_buffer.as_str(),
                    "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "tr" | "li"
                )
            {
                out.push('\n');
                added_block = true;
            }

            if !added_block && !in_script && !in_style {
                out.push(' ');
            }
        } else if !in_script && !in_style {
            if c == '&' {
                let mut entity = String::new();
                while let Some(&ec) = chars.peek() {
                    if ec == ';' || entity.len() > 8 || ec.is_whitespace() {
                        break;
                    }
                    entity.push(ec);
                    chars.next();
                }
                if let Some(';') = chars.peek() {
                    chars.next();
                    match entity.as_str() {
                        "amp" => out.push('&'),
                        "lt" => out.push('<'),
                        "gt" => out.push('>'),
                        "quot" => out.push('"'),
                        "apos" | "#39" => out.push('\''),
                        "nbsp" => out.push(' '),
                        _ => {
                            out.push('&');
                            out.push_str(&entity);
                            out.push(';');
                        }
                    }
                } else {
                    out.push('&');
                    out.push_str(&entity);
                }
            } else {
                out.push(c);
            }
        }
    }

    let mut cleaned = String::new();
    let mut last_was_newline = false;
    let mut last_was_space = false;

    for c in out.chars() {
        if c == '\n' {
            if !last_was_newline {
                cleaned.push('\n');
                last_was_newline = true;
                last_was_space = false;
            }
        } else if c.is_whitespace() {
            if !last_was_space && !last_was_newline {
                cleaned.push(' ');
                last_was_space = true;
            }
        } else {
            cleaned.push(c);
            last_was_newline = false;
            last_was_space = false;
        }
    }

    cleaned.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_html_tags() {
        let html = "<html><head><style>body { color: red; }</style></head><body><h1>Title</h1><p>Hello &amp; welcome to the &lt;Helix&gt; harness!&nbsp;</p><script>console.log('hi');</script><br>Goodbye.</body></html>";
        let text = strip_html_tags(html);
        assert_eq!(
            text,
            "Title\nHello & welcome to the <Helix> harness! \nGoodbye."
        );
    }

    #[test]
    fn results_are_read_from_a_search_page() {
        let result = |title: &str, excerpt: &str| {
            format!(
                "<div class=\"links_main result__body\"><h2 class=\"result__title\">\
                 <a href=\"//duckduckgo.com/l/?uddg=https%3A%2F%2Fx.org%2Fa+b%C3%A9&rut=1\">{title}</a></h2>\
                 <a class=\"result__snippet\" href=\"#\">{excerpt}</a></div>"
            )
        };
        let page = result("<b>Höhe</b> &amp; Tiefe", "日本語 excerpt")
            + "<div class=\"result__body\">é"
            + &result("", "no title")
            + &result("Second", "text").repeat(20);
        let found = search_results(&page);
        assert_eq!(found.len(), MAX_RESULTS);
        assert_eq!(
            found[0],
            "Title: Höhe & Tiefe\nURL: https://x.org/a bé\nSnippet: 日本語 excerpt\n"
        );
        assert!(search_results("result__body").is_empty());
    }

    /// Needs network access: shows whether the page still looks the way it is read here.
    #[tokio::test]
    #[ignore]
    async fn the_real_search_page_is_understood() {
        let args = json!({"query": "rust programming language"});
        let found = WebSearchTool::new().call(args).await.unwrap();
        assert!(found.contains("rust-lang.org"), "{found}");
    }

    #[test]
    fn broken_escapes_are_kept() {
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
        assert_eq!(percent_decode("%é1"), "%é1");
        assert_eq!(percent_decode("a%20b"), "a b");
    }
}
