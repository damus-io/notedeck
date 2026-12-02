//! The Web toolset's tools, as Dave runs them: `web_search` and `web_fetch`
//! (declared in [`agentium_core::agent_spec::web`]).
//!
//! Only a spec with no private data is offered these (a sub-agent, or a
//! spec of only web tools; [`AgentSpec::validate`] refuses one beside
//! private data). What that leaves to guard is the network the host itself
//! can reach: a page that tells the agent to fetch `http://127.0.0.1:…`
//! would read the user's local services. So a fetch goes only to a public
//! http(s) URL, checked on every redirect hop too
//! ([`HyperHttpClient::req_guarded`]), and connects only to public
//! addresses as the name *resolves* ([`HyperHttpClient::with_addr_check`]):
//! the URL check reads the host as written, which a name pointing at
//! `127.0.0.1`, or an address in a form only the system resolver reads
//! (`127.1`, `0x7f.0.0.1`), would get past.
//!
//! ## Search runs on Anthropic's side
//!
//! Searching needs someone's index, and scraping a search engine from here
//! doesn't last: DuckDuckGo's and Mojeek's HTML pages both served a bot
//! challenge within three requests. So `web_search` is one request to
//! Anthropic's Messages API with its server-side search tool
//! (`web_search_20250305`, one use): Anthropic runs the search, and the
//! answer's result blocks and citations become the tool's answer. It needs
//! nothing but the Anthropic key the researcher already runs on
//! ([`search_endpoint`]), and its cost (tokens plus [`SEARCH_CENTS`] a
//! search) rides back under `spent_cents` for the run's budget.
//!
//! [`AgentSpec::validate`]: agentium_core::agent_spec::AgentSpec::validate

use agentium_core::agent_spec::pricing::{self, Cost, Usage};
use agentium_core::agent_spec::provider::Endpoint;
use agentium_core::agent_spec::web::{WEB_FETCH, WEB_SEARCH};
use agentium_core::agent_spec::ModelRef;
use hyper::Uri;
use notedeck::network::{is_public, public_url, HyperHttpClient};
use serde_json::{json, Value};

use crate::backend::SPENT_CENTS;
use crate::tool_round::{block_on_own_runtime, ToolJob, CANCELLED};
use crate::tools::{AppToolCall, AppToolResponse};
use crate::ToolResponses;

/// The model a search request runs on: the cheapest Claude, since it only
/// reports what the search found.
pub(crate) const SEARCH_MODEL: &str = "claude-haiku-5-5";

/// What one server-side search costs, in cents: $10 per 1,000.
pub(crate) const SEARCH_CENTS: f64 = 1.0;

/// The `anthropic-version` a search request is sent under.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// The longest a search request may take.
const SEARCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The provider and model a search request goes to: the `anthropic`
/// provider (a profile of that slug, or the built-in keyed by
/// `ANTHROPIC_API_KEY`), resolved as a spec's model is.
pub(crate) fn search_endpoint() -> ModelRef {
    ModelRef {
        provider: "anthropic".to_owned(),
        model: SEARCH_MODEL.to_owned(),
    }
}

/// Most characters of a page's text a fetch answers; the rest is cut, and
/// the answer says so.
const MAX_TEXT_CHARS: usize = 20_000;

/// Results a search answers when the call names no count, and the most it
/// may name.
const DEFAULT_RESULTS: usize = 8;
const MAX_RESULTS: usize = 10;

/// Runs web tool calls. Build one per job: its HTTP clients' connections
/// belong to the runtime the job runs on.
pub(crate) struct WebClient {
    /// Fetches pages: connects only to public addresses.
    public_http: HyperHttpClient,
    /// Where searches go: Anthropic's Messages API ([`search_endpoint`],
    /// resolved); `None` on a host with no Anthropic key.
    search: Option<Endpoint>,
}

impl WebClient {
    /// A client searching through `search`, if any.
    pub(crate) fn new(search: Option<Endpoint>) -> Self {
        Self {
            public_http: HyperHttpClient::with_addr_check(is_public),
            search,
        }
    }

    /// Run the web tool `call`: its answer for the model, or an error.
    pub(crate) async fn call(&self, call: &AppToolCall) -> Result<Value, String> {
        let arg = |name: &str| call.args.get(name).and_then(Value::as_str);
        match call.name.as_str() {
            WEB_SEARCH => {
                let query = arg("query").ok_or("web_search needs a query")?;
                let count = call
                    .args
                    .get("count")
                    .and_then(Value::as_u64)
                    .map_or(DEFAULT_RESULTS, |n| (n as usize).clamp(1, MAX_RESULTS));
                self.search(query, count).await
            }
            WEB_FETCH => self.fetch(arg("url").ok_or("web_fetch needs a url")?).await,
            other => Err(format!("'{other}' isn't a web tool")),
        }
    }

    /// Search for `query` on Anthropic's side and answer its top `count`
    /// results, what the model made of them, and what it cost.
    async fn search(&self, query: &str, count: usize) -> Result<Value, String> {
        let Some(endpoint) = &self.search else {
            return Err(
                "web search isn't set up on this host: it runs on Anthropic's \
                        search, so set ANTHROPIC_API_KEY or add an `anthropic` provider \
                        profile. web_fetch still works if you know a URL."
                    .to_owned(),
            );
        };
        let mut request = reqwest::Client::builder()
            .timeout(SEARCH_TIMEOUT)
            .build()
            .map_err(|err| format!("search failed: {err}"))?
            .post(messages_url(&endpoint.base_url))
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .body(search_request(&endpoint.model, query).to_string());
        if let Some(key) = &endpoint.api_key {
            request = request.header("x-api-key", key);
        }
        let response = request
            .send()
            .await
            .map_err(|err| format!("search failed: {err}"))?;
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .map_err(|err| format!("search failed: HTTP {status}, not JSON: {err}"))?;
        if !status.is_success() {
            let message = body["error"]["message"].as_str().unwrap_or("no message");
            return Err(format!("search failed: HTTP {status}: {message}"));
        }
        search_answer(&body, &endpoint.model, query, count)
    }

    /// Fetch the public URL `url` and answer its text.
    async fn fetch(&self, url: &str) -> Result<Value, String> {
        let uri: Uri = url.parse().map_err(|_| format!("not a URL: {url}"))?;
        public_url(&uri)?;
        let response = self
            .public_http
            .req_guarded(
                url,
                "text/html,text/plain,application/json;q=0.9,*/*;q=0.5",
                &|uri| public_url(uri),
            )
            .await
            .map_err(|err| format!("fetch failed: {}", err.with_causes()))?;
        if response.status_code >= 400 {
            return Err(format!("fetch failed: HTTP {}", response.status_code));
        }
        let content_type = response.content_type.as_deref().unwrap_or("");
        let body = String::from_utf8_lossy(&response.bytes);
        let text = match page_kind(content_type, &body) {
            PageKind::Html => html_to_text(&body),
            PageKind::Text => body.into_owned(),
            PageKind::Other => {
                return Err(format!(
                    "{url} is {content_type}, not a page web_fetch can read"
                ))
            }
        };
        let cut = truncate_chars(text, MAX_TEXT_CHARS);
        Ok(json!({
            "url": url,
            "content_type": content_type,
            "text": cut.text,
            "truncated": cut.truncated,
        }))
    }
}

/// The job that runs the web tool `call` off the frame, searching through
/// `search`; the round's stop ends it.
pub(crate) fn job(call: AppToolCall, search: Option<Endpoint>) -> ToolJob {
    Box::new(move |ctx| {
        let value = block_on_own_runtime(async {
            let web = WebClient::new(search);
            tokio::select! {
                value = web.call(&call) => value,
                () = ctx.cancel().cancelled() => Err(CANCELLED.to_owned()),
            }
        })?;
        Ok(ToolResponses::App(AppToolResponse {
            tool: call.name,
            value,
        }))
    })
}

/// The Messages API URL under a provider's `base_url`
/// (`https://api.anthropic.com/v1` → `…/v1/messages`).
fn messages_url(base_url: &str) -> String {
    format!("{}/messages", base_url.trim_end_matches('/'))
}

/// The Messages API request that searches for `query` on `model`: one use
/// of the server-side search tool, then a short report citing it.
fn search_request(model: &str, query: &str) -> Value {
    json!({
        "model": model,
        "max_tokens": 1024,
        "tools": [{ "type": "web_search_20250305", "name": WEB_SEARCH, "max_uses": 1 }],
        "messages": [{
            "role": "user",
            "content": format!(
                "Search the web once for the query below, then report briefly what the \
                 results say, citing them.\n\nQuery: {query}"
            ),
        }],
    })
}

/// The tool's answer from a search request's response `body`: the first
/// `count` results (title, URL, the first text a citation quoted from it as
/// the snippet, and the page's age), the model's report as the summary, and
/// what the request cost on `model`.
fn search_answer(body: &Value, model: &str, query: &str, count: usize) -> Result<Value, String> {
    if body["stop_reason"] == "refusal" {
        return Err("the search was refused".to_owned());
    }
    let blocks = body["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut results = Vec::new();
    let mut summary = String::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("web_search_tool_result") => match &block["content"] {
                Value::Array(found) => results.extend(found.iter()),
                // An error is one object, not a list.
                error => {
                    let code = error["error_code"].as_str().unwrap_or("unknown error");
                    return Err(format!("search failed: {code}"));
                }
            },
            Some("text") => summary.push_str(block["text"].as_str().unwrap_or_default()),
            _ => {}
        }
    }
    let snippet = |url: &str| {
        blocks
            .iter()
            .filter_map(|b| b["citations"].as_array())
            .flatten()
            .find(|c| c["url"] == url)
            .and_then(|c| c["cited_text"].as_str())
            .unwrap_or_default()
    };
    let str_of = |v: &Value, key: &str| v[key].as_str().unwrap_or_default().to_owned();
    let results: Vec<Value> = results
        .into_iter()
        .filter(|r| r["url"].is_string())
        .take(count)
        .map(|r| {
            let url = str_of(r, "url");
            json!({
                "title": str_of(r, "title"),
                "snippet": snippet(&url),
                "page_age": str_of(r, "page_age"),
                "url": url,
            })
        })
        .collect();
    let mut answer = json!({
        "query": query,
        "results": results,
        "summary": summary.trim(),
    });
    let spent = search_cost(&body["usage"], model);
    if !spent.is_zero() {
        answer[SPENT_CENTS] = json!(spent.cents());
    }
    Ok(answer)
}

/// What a search request reported in `usage` cost on `model`: its tokens
/// at the model's rate (when the table lists it), plus [`SEARCH_CENTS`] a
/// search.
fn search_cost(usage: &Value, model: &str) -> Cost {
    let count = |key: &str| usage[key].as_u64().unwrap_or_default();
    let tokens = pricing::rate(model).map_or(Cost::ZERO, |rate| {
        rate.cost(Usage {
            input_tokens: count("input_tokens"),
            output_tokens: count("output_tokens"),
        })
    });
    let searches = usage["server_tool_use"]["web_search_requests"]
        .as_u64()
        .unwrap_or_default();
    tokens + Cost::from_cents(searches as f64 * SEARCH_CENTS)
}

/// How a fetched body is read.
#[derive(Debug, PartialEq, Eq)]
enum PageKind {
    /// Reduced to its readable text.
    Html,
    /// Answered as it is.
    Text,
    /// Not text: an image, a PDF, an archive.
    Other,
}

/// What `body`, served as `content_type`, is. A body served with no type
/// is read by a look at its start.
fn page_kind(content_type: &str, body: &str) -> PageKind {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "text/html" | "application/xhtml+xml" => PageKind::Html,
        "" if body.trim_start().starts_with('<') => PageKind::Html,
        "" => PageKind::Text,
        m if m.starts_with("text/") || m.ends_with("json") || m.ends_with("xml") => PageKind::Text,
        _ => PageKind::Other,
    }
}

/// Elements whose content is never text a reader sees.
const SKIPPED: [&str; 6] = ["script", "style", "noscript", "svg", "template", "head"];

/// Elements that start a new line in the text.
const BLOCKS: [&str; 22] = [
    "p",
    "div",
    "br",
    "li",
    "ul",
    "ol",
    "tr",
    "table",
    "section",
    "article",
    "header",
    "footer",
    "nav",
    "main",
    "aside",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "blockquote",
];

/// The readable text of an HTML page: the tags dropped, scripts and styles
/// with their content, block elements on lines of their own, the common
/// entities decoded, and whitespace collapsed. Not a parser; good enough
/// for a model to read a page.
pub(crate) fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 4);
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        push_text(&mut out, &rest[..lt]);
        rest = &rest[lt..];
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.find("-->").map_or("", |end| &after[end + 3..]);
            continue;
        }
        let Some(gt) = rest.find('>') else {
            rest = "";
            break;
        };
        let tag = &rest[1..gt];
        rest = &rest[gt + 1..];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if !closing && SKIPPED.contains(&name.as_str()) && !tag.ends_with('/') {
            rest = skip_element(rest, &name);
            continue;
        }
        if BLOCKS.contains(&name.as_str()) {
            out.push('\n');
        } else {
            out.push(' ');
        }
    }
    push_text(&mut out, rest);
    collapse_whitespace(&out)
}

/// `rest` past the end tag of the `name` element it is inside.
fn skip_element<'a>(rest: &'a str, name: &str) -> &'a str {
    let close = format!("</{name}");
    let lower = rest.to_ascii_lowercase();
    match lower.find(&close) {
        Some(at) => {
            let after = &rest[at..];
            after.find('>').map_or("", |gt| &after[gt + 1..])
        }
        None => "",
    }
}

/// Push `text` with its entities decoded.
fn push_text(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest
            .find(';')
            .filter(|&semi| semi <= 10)
            .and_then(|semi| Some((decode_entity(&rest[1..semi])?, semi)));
        match decoded {
            Some((c, semi)) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
}

/// The character an entity's name (between `&` and `;`) stands for.
fn decode_entity(name: &str) -> Option<char> {
    if let Some(num) = name.strip_prefix('#') {
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num.parse().ok()?,
        };
        return char::from_u32(code);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "rsquo" | "lsquo" => '\'',
        "rdquo" | "ldquo" => '"',
        _ => return None,
    })
}

/// Collapse each run of whitespace in a line to one space, trim every line,
/// and drop the empty ones.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut words = line.split_whitespace().peekable();
        if words.peek().is_none() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        for (i, word) in words.enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    out
}

/// A page's text, cut to the length a fetch answers.
#[derive(Debug, PartialEq, Eq)]
struct Cut {
    text: String,
    /// Whether anything was cut off.
    truncated: bool,
}

/// `text` cut to at most `max` characters.
fn truncate_chars(mut text: String, max: usize) -> Cut {
    let truncated = match text.char_indices().nth(max) {
        Some((at, _)) => {
            text.truncate(at);
            true
        }
        None => false,
    };
    Cut { text, truncated }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fetch client checks where a name resolves, not how it is
    /// written: with the URL check off, a name that resolves locally still
    /// never reaches a local address. Nothing listens on the port; the
    /// refusal comes before any connect.
    #[tokio::test]
    async fn the_fetch_client_refuses_names_that_resolve_locally() {
        let web = WebClient::new(None);
        // Windows' resolver doesn't expand the shorthand IPv4 forms ("No
        // such host is known"), so there `localhost` alone makes the point.
        let urls: &[&str] = if cfg!(windows) {
            &["http://localhost:9/"]
        } else {
            &["http://localhost:9/", "http://127.1:9/", "http://0x7f.1:9/"]
        };
        for &url in urls {
            let err = web
                .public_http
                .req_guarded(url, "*/*", &|_| Ok(()))
                .await
                .expect_err(url)
                .with_causes();
            assert!(err.contains("refused addresses"), "{url}: {err}");
        }
    }

    #[test]
    fn a_page_reduces_to_its_readable_text() {
        let html = r#"<!doctype html><html><head><title>Acme</title>
            <style>body { color: red }</style></head>
            <body><nav><a href="/">Home</a></nav>
            <!-- a comment <p>hidden</p> -->
            <h1>Acme&nbsp;Widgets</h1>
            <p>Plans from <b>$9</b>/mo &amp; up.</p>
            <script>var x = "<p>not text</p>";</script>
            <ul><li>Fast</li><li>Cheap &#8212; really</li></ul></body></html>"#;
        assert_eq!(
            html_to_text(html),
            "Home\nAcme Widgets\nPlans from $9 /mo & up.\nFast\nCheap — really"
        );
    }

    #[test]
    fn a_body_is_read_by_its_type() {
        assert_eq!(page_kind("text/html; charset=utf-8", ""), PageKind::Html);
        assert_eq!(page_kind("application/json", "{}"), PageKind::Text);
        assert_eq!(page_kind("text/plain", "hi"), PageKind::Text);
        assert_eq!(page_kind("", "  <html>"), PageKind::Html);
        assert_eq!(page_kind("application/pdf", "%PDF"), PageKind::Other);
        assert_eq!(page_kind("image/png", ""), PageKind::Other);
    }

    #[test]
    fn long_text_is_cut_on_a_char_boundary() {
        let cut = |text: &str, truncated| Cut {
            text: text.into(),
            truncated,
        };
        assert_eq!(truncate_chars("héllo".into(), 2), cut("hé", true));
        assert_eq!(truncate_chars("hi".into(), 2), cut("hi", false));
    }

    /// A response shaped as the web search docs show it: a search, its
    /// results, and a report citing one of them.
    fn searched() -> Value {
        json!({
            "type": "message",
            "stop_reason": "end_turn",
            "content": [
                { "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
                  "input": { "query": "idea journal apps" } },
                { "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [
                    { "type": "web_search_result", "url": "https://acme.example/pricing",
                      "title": "Acme pricing", "page_age": "April 30, 2025",
                      "encrypted_content": "Eq…" },
                    { "type": "web_search_result", "url": "https://b.example",
                      "title": "B", "encrypted_content": "Eq…" },
                    { "type": "web_search_result", "url": "https://c.example",
                      "title": "C", "encrypted_content": "Eq…" }
                ]},
                { "type": "text", "text": "Acme charges $9/mo.", "citations": [
                    { "type": "web_search_result_location", "url": "https://acme.example/pricing",
                      "title": "Acme pricing", "encrypted_index": "Eo…",
                      "cited_text": "Plans start at $9 per month" }
                ]}
            ],
            "usage": { "input_tokens": 10000, "output_tokens": 200,
                       "server_tool_use": { "web_search_requests": 1 } }
        })
    }

    /// The answer keeps each result's title, URL and age, takes a cited
    /// excerpt as its snippet, and the model's report as the summary.
    #[test]
    fn a_search_answers_its_results_and_report() {
        let answer = search_answer(&searched(), "unpriced-model", "idea journal apps", 2).unwrap();
        assert_eq!(answer["query"], "idea journal apps");
        assert_eq!(answer["summary"], "Acme charges $9/mo.");
        assert_eq!(
            answer["results"],
            json!([
                { "title": "Acme pricing", "url": "https://acme.example/pricing",
                  "snippet": "Plans start at $9 per month", "page_age": "April 30, 2025" },
                { "title": "B", "url": "https://b.example", "snippet": "", "page_age": "" }
            ])
        );
        // An unpriced model still pays for the search itself.
        assert_eq!(answer[SPENT_CENTS], json!(SEARCH_CENTS));
    }

    /// A priced model's tokens count on top of the search.
    #[test]
    fn a_search_costs_its_tokens_and_the_search() {
        let usage = &searched()["usage"];
        let rate = pricing::rate(SEARCH_MODEL).expect("the search model is priced");
        let tokens = rate.cost(Usage {
            input_tokens: 10000,
            output_tokens: 200,
        });
        assert_eq!(
            search_cost(usage, SEARCH_MODEL),
            tokens + Cost::from_cents(SEARCH_CENTS)
        );
        assert!(search_cost(&json!({}), SEARCH_MODEL).is_zero());
    }

    /// A search error comes back as one object in place of the list, and
    /// a refusal has no results: both are the tool's error.
    #[test]
    fn a_failed_or_refused_search_is_an_error() {
        let failed = json!({ "stop_reason": "end_turn", "content": [
            { "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1",
              "content": { "type": "web_search_tool_result_error",
                           "error_code": "too_many_requests" } }
        ]});
        let err = search_answer(&failed, SEARCH_MODEL, "q", 5).unwrap_err();
        assert!(err.contains("too_many_requests"), "{err}");
        let refused = json!({ "stop_reason": "refusal", "content": [] });
        assert!(search_answer(&refused, SEARCH_MODEL, "q", 5).is_err());
    }

    /// The request goes to the provider's Messages API, with its key, and
    /// asks for one server-side search of the query.
    #[tokio::test]
    async fn a_search_asks_the_messages_api_once() {
        let fake = crate::test_support::fake_openai::FakeOpenAi::completion(searched());
        let mut endpoint = fake.endpoint(SEARCH_MODEL);
        endpoint.api_key = Some("sk-ant-test".into());
        let web = WebClient::new(Some(endpoint));
        let call = AppToolCall {
            name: WEB_SEARCH.into(),
            args: json!({ "query": "idea journal apps", "count": 1 }),
        };
        let answer = web.call(&call).await.unwrap();
        assert_eq!(answer["results"].as_array().unwrap().len(), 1);

        let request = fake.request();
        assert!(request.starts_with("POST /v1/messages "), "{request}");
        let head = request.to_ascii_lowercase();
        assert!(head.contains("x-api-key: sk-ant-test"), "{request}");
        assert!(head.contains("anthropic-version: 2023-06-01"), "{request}");
        assert!(
            request.contains(r#""type":"web_search_20250305""#),
            "{request}"
        );
        assert!(request.contains(r#""max_uses":1"#), "{request}");
        assert!(request.contains("Query: idea journal apps"), "{request}");
    }

    /// With no Anthropic key, a search says how to get one, and sends
    /// nothing.
    #[tokio::test]
    async fn a_search_with_no_key_says_how_to_set_one() {
        let client = WebClient::new(None);
        let call = AppToolCall {
            name: WEB_SEARCH.into(),
            args: json!({ "query": "x" }),
        };
        let err = client.call(&call).await.unwrap_err();
        assert!(err.contains("ANTHROPIC_API_KEY"), "{err}");
    }
}
