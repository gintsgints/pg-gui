/// AI edits of SQL statements via the Anthropic Messages API: error fixes
/// and changes the user describes, each returned for the user to confirm.
///
/// The API key comes from the config's `ai_api_key`, falling back to
/// `ANTHROPIC_API_KEY`; the model from the config's `ai_model`, falling
/// back to `PG_GUI_AI_MODEL` (defaults to `claude-opus-4-8`). The config's
/// `ai_prompt` is appended to the system prompts when set.
use std::time::Duration;

use ureq::config::IpFamily;

const API_URL: &str = "https://api.anthropic.com/v1/messages";

/// Retries after the first attempt when the API is rate limiting or
/// overloaded. An edit is interactive: someone is waiting at the cursor,
/// so a couple of short retries are worth it and a long queue is not.
const MAX_RETRIES: u32 = 2;

/// Longest single wait before a retry. A `retry-after` beyond this fails
/// straight away and says how long to wait, rather than freezing the request
/// that long.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(8);
const DEFAULT_MODEL: &str = "claude-opus-4-8";

const FIX_SYSTEM_PROMPT: &str = "You fix PostgreSQL in a SQL editor. \
The user provides SQL text (one statement, or the part of a script they selected) and the errors \
reported for it, each with its line and column within that text. Respond with ONLY the corrected \
text, complete, to replace the original. \
Change only what the errors require and keep the rest — formatting, casing, comments — as written. \
No markdown fences, no commentary, no explanation — output raw SQL text only.";

const REVISE_SYSTEM_PROMPT: &str = "You edit PostgreSQL in a SQL editor. \
The user provides SQL text (one statement, or the part of a script they selected) and a \
description of the change they want; empty text means they want new SQL written. Respond with \
ONLY the resulting SQL, complete, to replace the original text. \
Keep everything the request does not touch — formatting, casing, comments — as written. \
No markdown fences, no commentary, no explanation — output raw SQL text only.";

/// Output cap for a fix or a requested change. Both return the whole
/// statement, which may be a routine body thousands of tokens long.
const FIX_MAX_TOKENS: u32 = 8192;

/// The key to use for AI requests: the one configured in the app config,
/// or `ANTHROPIC_API_KEY` from the environment when the config is empty.
/// The config wins so an app-specific key can override a globally set one.
pub fn api_key(configured: &str) -> Option<String> {
    let configured = configured.trim();
    if !configured.is_empty() {
        return Some(configured.to_string());
    }
    std::env::var("ANTHROPIC_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
}

/// The model to use for AI requests: the one configured in the app config,
/// or `PG_GUI_AI_MODEL` from the environment, or the built-in default.
/// The config wins so an app-specific model can override a globally set one.
pub fn model(configured: &str) -> String {
    let configured = configured.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    std::env::var("PG_GUI_AI_MODEL")
        .ok()
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

/// Ask for `statement` corrected so that `problems` (one line each, as
/// [`problem`] writes them) go away. The answer is the whole statement, to
/// replace the original.
pub fn fix(
    api_key: &str,
    model: &str,
    prompt_addition: &str,
    statement: &str,
    problems: &[String],
) -> Result<String, String> {
    let problems = problems.join("\n");
    let user_message = format!(
        "<statement>{statement}</statement>\n<errors>\n{problems}\n</errors>\n\
         Provide the corrected statement."
    );
    let text = ask(
        api_key,
        model,
        &system_prompt(FIX_SYSTEM_PROMPT, prompt_addition),
        &user_message,
        FIX_MAX_TOKENS,
    )?;
    let text = strip_fences(&text);
    if text.is_empty() {
        Err("the model returned no fix".to_string())
    } else {
        Ok(text.to_string())
    }
}

/// Ask for `statement` rewritten as `instruction` describes; an empty
/// statement asks for a new one. The answer is the whole statement, to
/// replace the original.
pub fn revise(
    api_key: &str,
    model: &str,
    prompt_addition: &str,
    statement: &str,
    instruction: &str,
) -> Result<String, String> {
    let user_message = format!(
        "<statement>{statement}</statement>\n<request>{instruction}</request>\n\
         Provide the rewritten statement."
    );
    let text = ask(
        api_key,
        model,
        &system_prompt(REVISE_SYSTEM_PROMPT, prompt_addition),
        &user_message,
        FIX_MAX_TOKENS,
    )?;
    let text = strip_fences(&text);
    if text.is_empty() {
        Err("the model returned no change".to_string())
    } else {
        Ok(text.to_string())
    }
}

/// One error line for [`fix`]: `message` placed at `offset` (a byte offset
/// into `statement`) as a 1-based line and column within the statement.
pub fn problem(statement: &str, offset: usize, message: &str) -> String {
    let mut offset = offset.min(statement.len());
    while !statement.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &statement[..offset];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .chars()
        .count()
        + 1;
    format!("line {line}, column {column}: {message}")
}

/// One line of [`line_diff`]'s answer.
#[derive(Debug, PartialEq, Eq)]
pub enum DiffLine {
    Same(String),
    Removed(String),
    Added(String),
}

/// The lines of `old` and `new` as a diff: a longest common subsequence of
/// lines kept, removals before additions where they differ. A statement is
/// a few dozen lines at most, so the quadratic table is no concern.
pub fn line_diff(old: &str, new: &str) -> Vec<DiffLine> {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    // common[i][j]: length of the LCS of old[i..] and new[j..].
    let mut common = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            common[i][j] = if old[i] == new[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut diff = Vec::new();
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            diff.push(DiffLine::Same(old[i].to_string()));
            i += 1;
            j += 1;
        } else if j == new.len() || (i < old.len() && common[i + 1][j] >= common[i][j + 1]) {
            diff.push(DiffLine::Removed(old[i].to_string()));
            i += 1;
        } else {
            diff.push(DiffLine::Added(new[j].to_string()));
            j += 1;
        }
    }
    diff
}

/// `base` with the config's `ai_prompt` appended when one is set.
fn system_prompt(base: &str, prompt_addition: &str) -> String {
    let prompt_addition = prompt_addition.trim();
    if prompt_addition.is_empty() {
        base.to_string()
    } else {
        format!("{base}\n\n{prompt_addition}")
    }
}

/// `text` without a surrounding markdown code fence. The prompt asks for raw
/// SQL, but a fix replaces the statement, so a stray fence would land in the
/// buffer.
fn strip_fences(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(inner) = trimmed
        .strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
    else {
        return trimmed;
    };
    // The opening fence may carry a language tag (```sql).
    inner
        .split_once('\n')
        .map_or(inner, |(_, body)| body)
        .trim()
}

/// Send one Messages request (retrying rate limits and overload) and return
/// the text of its answer, empty when the model wrote none.
fn ask(
    api_key: &str,
    model: &str,
    system: &str,
    user_message: &str,
    max_tokens: u32,
) -> Result<String, String> {
    let body = serde_json::json!({
        "model": model,
        "max_tokens": max_tokens,
        "system": system,
        "output_config": { "effort": "low" },
        "messages": [
            { "role": "user", "content": user_message }
        ],
    });

    let mut attempt = 0;
    let json = loop {
        match send(api_key, &body)? {
            Reply::Ok(json) => break json,
            Reply::Failed {
                status,
                retry_after,
                detail,
            } => {
                let error = format!("API error {status}: {detail}");
                match retry_delay(status, retry_after.as_deref(), attempt) {
                    Retry::After(delay) => std::thread::sleep(delay),
                    Retry::TooLong(wait) => {
                        return Err(format!(
                            "{error} (rate limited — try again in {}s)",
                            wait.as_secs()
                        ));
                    }
                    Retry::No => return Err(error),
                }
                attempt += 1;
            }
        }
    };

    if json["stop_reason"].as_str() == Some("refusal") {
        return Err("the model declined this request".to_string());
    }

    let text: String = json["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect()
        })
        .unwrap_or_default();

    if text.is_empty() && json["stop_reason"].as_str() == Some("max_tokens") {
        return Err("the answer hit the token limit before any text".to_string());
    }
    Ok(text)
}

/// One request's answer: the parsed body of a success, or what a failure
/// said — its status, its `retry-after` header, and the API's own message.
enum Reply {
    Ok(serde_json::Value),
    Failed {
        status: u16,
        retry_after: Option<String>,
        detail: String,
    },
}

/// Send one Messages request. Transport failures are errors; an HTTP error
/// status is a [`Reply::Failed`] the caller may retry.
fn send(api_key: &str, body: &serde_json::Value) -> Result<Reply, String> {
    let mut response = match post(api_key, body, IpFamily::Any) {
        Err(ureq::Error::Io(err)) if address_family_blocked(&err) => {
            tracing::warn!("AI request failed ({err}); retrying over IPv4 only");
            post(api_key, body, IpFamily::Ipv4Only)
        }
        other => other,
    }
    .map_err(|e| format!("request failed: {e}"))?;

    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .map(String::from);
    let raw = response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("bad response: {e}"))?;
    let parsed = serde_json::from_str::<serde_json::Value>(&raw);

    if !status.is_success() {
        let detail = parsed
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(String::from))
            .unwrap_or_default();
        return Ok(Reply::Failed {
            status: status.as_u16(),
            retry_after,
            detail,
        });
    }
    parsed
        .map(Reply::Ok)
        .map_err(|e| format!("bad response: {e}"))
}

/// POST one Messages request, connecting over `family`.
fn post(
    api_key: &str,
    body: &serde_json::Value,
    family: IpFamily,
) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    // ureq 3 turns a non-2xx status into `Error::StatusCode` without the body;
    // the API puts its explanation there, so read the status off the response
    // ourselves instead.
    ureq::post(API_URL)
        .config()
        .http_status_as_error(false)
        .ip_family(family)
        .build()
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .send_json(body)
}

/// Whether a connect failed in a way that means this address family is not
/// usable here, so the other might be. ureq moves on to the next resolved
/// address only for "refused"/"unreachable"; on macOS a VPN or firewall that
/// blocks IPv6 (the API resolves to an IPv6 address first) surfaces instead
/// as `ENOTCONN` ("Socket is not connected") or `EACCES`, and ureq gives up
/// where curl and browsers would fall back to IPv4.
fn address_family_blocked(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotConnected | std::io::ErrorKind::PermissionDenied
    )
}

/// Whether, and when, to retry a failed request.
#[derive(Debug, PartialEq, Eq)]
enum Retry {
    /// Retry after this long.
    After(Duration),
    /// Retryable, but the server asked for a longer wait than
    /// [`MAX_RETRY_WAIT`]; give up and pass the wait on.
    TooLong(Duration),
    /// Not worth retrying: a client error, or the retries are used up.
    No,
}

/// Decide on a retry for the `attempt`th failure (0-based). Rate limits
/// (429), overload (529) and transient server errors are retried; the
/// `retry-after` header (whole seconds) sets the wait when present, else the
/// wait doubles from one second.
fn retry_delay(status: u16, retry_after: Option<&str>, attempt: u32) -> Retry {
    if !matches!(status, 429 | 500 | 502 | 503 | 504 | 529) || attempt >= MAX_RETRIES {
        return Retry::No;
    }
    let delay = retry_after
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or_else(|| Duration::from_secs(1 << attempt), Duration::from_secs);
    if delay > MAX_RETRY_WAIT {
        Retry::TooLong(delay)
    } else {
        Retry::After(delay)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{DiffLine, MAX_RETRIES, Retry, line_diff, problem, retry_delay, strip_fences};

    #[test]
    fn a_fix_diffs_by_line() {
        use DiffLine::{Added, Removed, Same};
        let s = |text: &str| text.to_string();
        assert_eq!(
            line_diff(
                "select id, name\n  frm orders\n where id = 1;",
                "select id, name\n  from orders\n where id = 1;"
            ),
            vec![
                Same(s("select id, name")),
                Removed(s("  frm orders")),
                Added(s("  from orders")),
                Same(s(" where id = 1;")),
            ]
        );
        assert_eq!(line_diff("a", "a\nb"), vec![Same(s("a")), Added(s("b"))]);
        assert_eq!(line_diff("a\nb", "b"), vec![Removed(s("a")), Same(s("b"))]);
    }

    #[test]
    fn problems_are_placed_by_line_and_column_within_the_statement() {
        let statement = "select *\n  frm orders;";
        assert_eq!(
            problem(statement, 11, "syntax error at or near \"frm\""),
            "line 2, column 3: syntax error at or near \"frm\""
        );
        assert_eq!(problem(statement, 0, "x"), "line 1, column 1: x");
        // Past the end clamps to the end.
        assert_eq!(problem("select", 99, "x"), "line 1, column 7: x");
    }

    #[test]
    fn a_fenced_fix_loses_its_fence() {
        assert_eq!(strip_fences("```sql\nselect 1;\n```"), "select 1;");
        assert_eq!(strip_fences("```\nselect 1;\n```\n"), "select 1;");
        assert_eq!(strip_fences("  select 1;\n"), "select 1;");
    }

    #[test]
    fn rate_limits_wait_as_long_as_the_server_asks() {
        assert_eq!(
            retry_delay(429, Some("3"), 0),
            Retry::After(Duration::from_secs(3))
        );
        assert_eq!(
            retry_delay(529, Some(" 1 "), 1),
            Retry::After(Duration::from_secs(1))
        );
    }

    #[test]
    fn without_retry_after_the_wait_doubles() {
        assert_eq!(
            retry_delay(503, None, 0),
            Retry::After(Duration::from_secs(1))
        );
        assert_eq!(
            retry_delay(503, None, 1),
            Retry::After(Duration::from_secs(2))
        );
        // An HTTP-date (or junk) is not whole seconds; fall back the same way.
        assert_eq!(
            retry_delay(429, Some("Wed, 21 Oct 2026 07:28:00 GMT"), 0),
            Retry::After(Duration::from_secs(1))
        );
    }

    #[test]
    fn a_long_wait_is_handed_back_instead_of_slept() {
        assert_eq!(
            retry_delay(429, Some("30"), 0),
            Retry::TooLong(Duration::from_secs(30))
        );
    }

    #[test]
    fn client_errors_and_spent_retries_are_final() {
        for status in [400, 401, 403, 404, 413] {
            assert_eq!(retry_delay(status, Some("1"), 0), Retry::No, "{status}");
        }
        assert_eq!(retry_delay(429, Some("1"), MAX_RETRIES), Retry::No);
    }
}
