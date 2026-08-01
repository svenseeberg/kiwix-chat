//! Recovery of tool calls that the backend left inside the assistant's text.
//!
//! An OpenAI-compatible server is expected to parse the model's native tool-call
//! syntax and report it in `delta.tool_calls`. llama.cpp only does so when it is
//! started with `--jinja` *and* it recognises the chat template's tool format;
//! otherwise the call reaches us as ordinary answer text, in whatever shape the
//! model happens to use:
//!
//! ```text
//! {"name": "calculate", "arguments": {"expression": "1 + 3"}}
//! <tool_call>{"name": "calculate", "arguments": {…}}</tool_call>
//! calculate(expression="1 + 3")
//! !calculate{expr: "1 + 3"}
//! {"expression": "1 + 3"}
//! ```
//!
//! [`ToolCallGate`] holds such text back instead of showing it as an answer, and
//! converts it into real [`ToolCall`]s at the end of the stream. Recovery is
//! always checked against the advertised tools, in decreasing order of evidence:
//! the text names a known tool inside JSON, it names one in another syntax, or —
//! last resort, for backends that drop the name and stream only the arguments —
//! its keys fit exactly one tool's schema. JSON that merely happens to have a
//! `name` field is still displayed as text.

use serde_json::{Map, Value};

use super::types::{FunctionCall, Tool, ToolCall};

/// Literal markers that introduce a hand-written tool call regardless of which
/// tool it names. `keep` is the number of leading bytes of the match that belong
/// to the preceding answer text.
const MARKERS: [(&str, usize); 4] = [
    ("<tool_call>", 0),
    ("<|tool_call|>", 0),
    ("[TOOL_CALLS]", 0),
    ("\n{", 1),
];

/// Llama-3.1-style wrapper: `<function=calculate>{"expression": "1 + 3"}`.
const FN_TAG: &str = "<function=";

/// What recovery needs to know about an advertised tool: its name and the
/// parameters of its JSON schema. The schema is what makes it possible to
/// reconstruct a call the model wrote by hand, where the tool name may be
/// missing and arguments may be positional or slightly misnamed.
pub(super) struct ToolSpec {
    name: String,
    /// Declared parameter names.
    properties: Vec<String>,
    /// Required parameter names, in schema order (used for positional arguments).
    required: Vec<String>,
}

impl ToolSpec {
    fn new(tool: &Tool) -> Self {
        let params = &tool.function.parameters;
        let strings = |value: Option<&Value>| -> Vec<String> {
            value
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default()
        };
        Self {
            name: tool.function.name.clone(),
            properties: params
                .get("properties")
                .and_then(Value::as_object)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default(),
            required: strings(params.get("required")),
        }
    }

    /// Whether `args` could be a complete argument object for this tool: every
    /// required parameter present and no parameter the schema does not declare.
    /// Tools without parameters are never matched this way, since an empty
    /// object would fit them all.
    fn matches_args(&self, args: &Map<String, Value>) -> bool {
        !self.properties.is_empty()
            && self.required.iter().all(|r| args.contains_key(r))
            && args.keys().all(|k| self.properties.contains(k))
    }
}

/// How the very start of the model's output should be treated.
enum Start {
    /// It opens a possible tool call: withhold everything.
    Hold,
    /// It is prose: stream it.
    Stream,
    /// Too short to tell; keep buffering.
    Wait,
}

/// Where a tool name written into the text starts a call.
enum Named {
    /// A call starts at this byte offset; everything before it is answer text.
    Found(usize),
    /// A name at this offset may open a call, but what follows is not yet
    /// conclusive: emit up to it and keep the rest buffered.
    Pending(usize),
    None,
}

/// Gate between the streamed answer text and the UI: passes prose straight
/// through, but withholds anything that may turn out to be a text-encoded tool
/// call until the stream ends.
pub(super) struct ToolCallGate {
    /// The tools advertised for this request; recovery is limited to these.
    specs: Vec<ToolSpec>,
    /// Strings whose partially received prefix must not be emitted yet, because
    /// it may still grow into the opening of a tool call.
    openers: Vec<String>,
    /// Text handed to the caller so far (becomes the assistant message content).
    emitted: String,
    /// Withheld text, either a tool call or prose flushed at end of stream.
    held: String,
    /// Once true, everything is withheld until `finish`.
    holding: bool,
    /// Whether any answer text has been emitted (start-of-output heuristics stop).
    started: bool,
}

impl ToolCallGate {
    pub(super) fn new(tools: &[Tool]) -> Self {
        let specs: Vec<ToolSpec> = tools.iter().map(ToolSpec::new).collect();
        let mut openers: Vec<String> = MARKERS
            .iter()
            .map(|(m, _)| (*m).to_string())
            .chain(["```".to_string()])
            .collect();
        for spec in &specs {
            openers.push(spec.name.clone());
            openers.push(format!("!{}", spec.name));
            openers.push(format!("\n{}", spec.name));
            openers.push(format!("{FN_TAG}{}", spec.name));
        }
        Self {
            specs,
            openers,
            emitted: String::new(),
            held: String::new(),
            holding: false,
            started: false,
        }
    }

    /// Feed a fragment of answer text (reasoning is handled before this point).
    pub(super) fn feed(&mut self, text: &str, on_token: &mut impl FnMut(&str)) {
        self.held.push_str(text);
        // Without advertised tools there is nothing to recover, so never withhold.
        if self.specs.is_empty() {
            self.flush(on_token);
            return;
        }
        if self.holding || self.held.is_empty() {
            return;
        }
        // A marker anywhere in the stream switches to withholding.
        if let Some((pos, keep)) = first_marker(&self.held) {
            self.emit(pos + keep, on_token);
            self.holding = true;
            return;
        }
        if !self.started {
            let ws = self.held.len() - self.held.trim_start().len();
            if ws == self.held.len() {
                return; // only whitespace so far: wait for the first real character
            }
            match self.classify_start(ws) {
                Start::Wait => return,
                Start::Hold => {
                    self.holding = true;
                    return;
                }
                // Ordinary prose: the leading whitespace goes out with it.
                Start::Stream => self.started = true,
            }
        }
        // A tool name introducing an argument list, e.g. `calculate(x=1)`.
        match self.find_named_call() {
            Named::Found(pos) => {
                self.emit(pos, on_token);
                self.holding = true;
                return;
            }
            Named::Pending(pos) => {
                self.emit(pos, on_token);
                return;
            }
            Named::None => {}
        }
        // Emit everything except a trailing fragment that may still grow into an opener.
        let safe = self.held.len() - self.hold_tail();
        self.emit(safe, on_token);
    }

    /// End of stream: `streamed` are the tool calls the backend reported itself.
    /// Returns the assistant message content and the tool calls to execute.
    pub(super) fn finish(
        mut self,
        streamed: Vec<ToolCall>,
        on_token: &mut impl FnMut(&str),
    ) -> (String, Vec<ToolCall>) {
        // Only fall back when the backend reported no tool calls of its own.
        if streamed.is_empty() {
            let recovered = recover_tool_calls(&self.held, &self.specs);
            if !recovered.is_empty() {
                // The withheld text *was* the call: keep it out of the transcript.
                return (self.emitted, recovered);
            }
        }
        self.flush(on_token);
        (self.emitted, streamed)
    }

    /// Decide what to do with the first non-whitespace output, which begins at
    /// byte `ws` of the withheld text.
    fn classify_start(&self, ws: usize) -> Start {
        let rest = &self.held[ws..];
        if rest.starts_with('{') || rest.starts_with('[') {
            return Start::Hold;
        }
        if let Some(fence) = rest.strip_prefix("```") {
            // Inside a fence, decide on the first character of the fenced body:
            // models often wrap a tool call in ```json, but a real code block
            // must keep streaming.
            let Some((_info, body)) = fence.split_once('\n') else {
                return Start::Wait; // still inside the info string
            };
            let body = body.trim_start();
            if body.is_empty() {
                return Start::Wait;
            }
            return if body.starts_with('{') || body.starts_with('[') {
                Start::Hold
            } else {
                Start::Stream
            };
        }
        // A prefix of something that opens a call: decide once more text arrives.
        if self
            .openers
            .iter()
            .any(|o| o.len() > rest.len() && o.starts_with(rest))
        {
            return Start::Wait;
        }
        Start::Stream
    }

    /// Look for an advertised tool name that opens a call in the withheld text.
    fn find_named_call(&self) -> Named {
        for (start, after_name) in call_starts(&self.held, &self.specs) {
            match blob_start(&self.held[after_name..]) {
                Blob::Yes => return Named::Found(start),
                Blob::Unknown => return Named::Pending(start),
                Blob::No => {}
            }
        }
        Named::None
    }

    /// Number of trailing bytes that must stay buffered because they may still
    /// grow into the opening of a tool call.
    fn hold_tail(&self) -> usize {
        self.openers
            .iter()
            .map(|o| hold_back(&self.held, o))
            .max()
            .unwrap_or(0)
    }

    /// Hand the first `n` bytes of the withheld text to the caller.
    fn emit(&mut self, n: usize, on_token: &mut impl FnMut(&str)) {
        if n == 0 {
            return;
        }
        let out = self.held[..n].to_string();
        self.held.drain(..n);
        self.emitted.push_str(&out);
        on_token(&out);
    }

    fn flush(&mut self, on_token: &mut impl FnMut(&str)) {
        let n = self.held.len();
        self.emit(n, on_token);
    }
}

/// Position of the earliest complete marker in `buf`, with its `keep` length.
fn first_marker(buf: &str) -> Option<(usize, usize)> {
    MARKERS
        .iter()
        .filter_map(|(pat, keep)| buf.find(pat).map(|pos| (pos, *keep)))
        .min_by_key(|(pos, _)| *pos)
}

/// Length of the longest suffix of `buf` that is a (proper) prefix of `tag`, i.e.
/// how many trailing bytes must be held back in case a marker is still forming.
pub(super) fn hold_back(buf: &str, tag: &str) -> usize {
    let b = buf.as_bytes();
    let t = tag.as_bytes();
    let max = (t.len() - 1).min(b.len());
    (1..=max)
        .rev()
        .find(|&k| b[b.len() - k..] == t[..k])
        .unwrap_or(0)
}

/// Extract tool calls encoded in assistant text, keeping only those that resolve
/// to one of `specs`. Returns an empty vector if the text is just an answer.
pub(super) fn recover_tool_calls(text: &str, specs: &[ToolSpec]) -> Vec<ToolCall> {
    if specs.is_empty() {
        return Vec::new();
    }
    let mut calls = json_calls(text, specs);
    if calls.is_empty() {
        calls = syntax_calls(text, specs);
    }
    if calls.is_empty() {
        calls = nameless_calls(text, specs);
    }
    // Synthesize ids so tool results can be matched back to their call.
    for (i, call) in calls.iter_mut().enumerate() {
        if call.id.is_empty() {
            call.id = format!("call_{}", i + 1);
        }
    }
    calls
}

/// A tool call as found in the text, before it is matched against a schema.
struct RawCall {
    id: String,
    name: String,
    args: Value,
}

/// Calls whose JSON carries the tool name, e.g. `{"name": …, "arguments": …}`.
fn json_calls(text: &str, specs: &[ToolSpec]) -> Vec<ToolCall> {
    for payload in candidate_payloads(text) {
        let mut raw = Vec::new();
        for value in json_values(&payload) {
            collect_calls(&value, &mut raw);
        }
        let calls: Vec<ToolCall> = raw
            .into_iter()
            .filter_map(|r| {
                let spec = specs.iter().find(|s| s.name == r.name)?;
                Some(build_call(spec, r.id, r.args))
            })
            .collect();
        if !calls.is_empty() {
            return calls;
        }
    }
    Vec::new()
}

/// Calls written in a non-JSON syntax, where the name precedes the arguments:
/// `calculate(expression="1 + 3")`, `!calculate{expr: "1 + 3"}`,
/// `<function=calculate>{…}`, or a name followed by a ```json fenced object.
fn syntax_calls(text: &str, specs: &[ToolSpec]) -> Vec<ToolCall> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some((spec, after_name)) = next_name(text, pos, specs) {
        pos = after_name;
        let body = after_name + skip_separators(&text[after_name..]);
        if let Some((args, len)) = take_blob(spec, &text[body..]) {
            out.push(build_call(spec, String::new(), args));
            pos = body + len;
        }
    }
    out
}

/// Last resort: the text is only an arguments object, because the backend
/// reported neither the tool call nor the name the model emitted for it. Accept
/// it when its keys fit exactly one advertised tool, so nothing is guessed.
fn nameless_calls(text: &str, specs: &[ToolSpec]) -> Vec<ToolCall> {
    for payload in candidate_payloads(text) {
        for value in json_values(&payload) {
            let Value::Object(map) = &value else { continue };
            // A `name` field means the model did say which tool it wanted; if it
            // was not a known one, this is not a call we may execute.
            if map.is_empty() || map.contains_key("name") {
                continue;
            }
            let mut fits = specs.iter().filter(|s| s.matches_args(map));
            if let (Some(spec), None) = (fits.next(), fits.next()) {
                return vec![build_call(spec, String::new(), value.clone())];
            }
        }
    }
    Vec::new()
}

/// Substrings of `text` that may contain the JSON of one or more tool calls, in
/// the order they should be tried.
fn candidate_payloads(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (open, close) in [
        ("<tool_call>", "</tool_call>"),
        ("<|tool_call|>", "<|/tool_call|>"),
    ] {
        let blocks = extract_between(text, open, close);
        if !blocks.is_empty() {
            out.push(blocks.join("\n"));
        }
    }
    if let Some((_, after)) = text.split_once("[TOOL_CALLS]") {
        out.push(after.to_string());
    }
    let fenced = extract_fenced(text);
    if !fenced.is_empty() {
        out.push(fenced.join("\n"));
    }
    out.push(text.trim().to_string());
    out
}

/// All `open`…`close` blocks in `text`; an unterminated block runs to the end,
/// since models frequently omit the closing marker.
fn extract_between<'a>(text: &'a str, open: &str, close: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        let body = &rest[start + open.len()..];
        let (block, next) = match body.find(close) {
            Some(end) => (&body[..end], &body[end + close.len()..]),
            None => (body, ""),
        };
        out.push(block);
        rest = next;
    }
    out
}

/// Bodies of all fenced code blocks, without their info strings.
fn extract_fenced(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let Some((_info, body)) = after.split_once('\n') else {
            break;
        };
        let (block, next) = match body.find("```") {
            Some(end) => (&body[..end], &body[end + 3..]),
            None => (body, ""),
        };
        out.push(block);
        rest = next;
    }
    out
}

/// Every JSON value at the start of `payload`; stops at the first syntax error,
/// so trailing prose or markers are ignored.
fn json_values(payload: &str) -> Vec<Value> {
    serde_json::Deserializer::from_str(payload)
        .into_iter::<Value>()
        .map_while(Result::ok)
        .collect()
}

/// Collect tool calls from a JSON value, accepting the shapes local models emit:
/// a bare `{"name", "arguments"}` object, an array of them, an OpenAI-style
/// `{"function": {…}}` wrapper, or a `{"tool_calls": […]}` envelope.
fn collect_calls(value: &Value, out: &mut Vec<RawCall>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_calls(item, out);
            }
        }
        Value::Object(map) => {
            if let Some(nested) = map.get("tool_calls").or_else(|| map.get("tool_call")) {
                collect_calls(nested, out);
                return;
            }
            let inner = map.get("function").and_then(Value::as_object);
            let src = inner.unwrap_or(map);
            let Some(name) = ["name", "tool_name", "tool"]
                .iter()
                .filter_map(|k| src.get(*k).and_then(Value::as_str))
                .find(|n| !n.is_empty())
            else {
                return;
            };
            let args = ["arguments", "parameters", "args", "tool_input", "input"]
                .iter()
                .filter_map(|k| src.get(*k))
                .find(|v| !v.is_null());
            out.push(RawCall {
                id: map
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                name: name.to_string(),
                args: args.cloned().unwrap_or(Value::Null),
            });
        }
        _ => {}
    }
}

/// Build a tool call for `spec` from arguments parsed out of the text.
fn build_call(spec: &ToolSpec, id: String, args: Value) -> ToolCall {
    ToolCall {
        id,
        kind: "function".to_string(),
        function: FunctionCall {
            name: spec.name.clone(),
            arguments: encode_args(spec, args),
        },
    }
}

/// Render arguments as the JSON string a tool call carries, repairing what
/// models get wrong when they write a call by hand: arguments nested in a JSON
/// string, a bare value instead of an object, and — for tools with a single
/// parameter, where the intent is unambiguous — a misnamed argument.
fn encode_args(spec: &ToolSpec, args: Value) -> String {
    // Arguments travel as a JSON string; unwrap one level of encoding.
    let value = match args {
        Value::String(s) => serde_json::from_str(&s).unwrap_or(Value::String(s)),
        other => other,
    };
    match value {
        Value::Null => "{}".to_string(),
        Value::Object(map) => Value::Object(rename_lone_arg(spec, map)).to_string(),
        // A bare value: it can only be the tool's first required argument.
        other => match spec.required.first().or(spec.properties.first()) {
            Some(name) => {
                let mut map = Map::new();
                map.insert(name.clone(), other);
                Value::Object(map).to_string()
            }
            None => "{}".to_string(),
        },
    }
}

/// Rename the sole argument of a single-parameter tool if the model invented a
/// name for it (`{"expr": …}` for `calculate(expression)`).
fn rename_lone_arg(spec: &ToolSpec, map: Map<String, Value>) -> Map<String, Value> {
    let [want] = spec.properties.as_slice() else {
        return map;
    };
    if map.len() != 1 || map.contains_key(want) {
        return map;
    }
    map.into_iter()
        .map(|(_, value)| (want.clone(), value))
        .collect()
}

/// The earliest advertised tool name at or after `from`, with the byte offset
/// just after it. The name must not be part of a longer identifier.
fn next_name<'a>(text: &str, from: usize, specs: &'a [ToolSpec]) -> Option<(&'a ToolSpec, usize)> {
    specs
        .iter()
        .filter_map(|spec| {
            text.get(from..)?
                .match_indices(&spec.name)
                .map(|(i, _)| from + i)
                .find(|&i| !word_char_before(text, i))
                .map(|i| (i + spec.name.len(), spec))
        })
        .min_by_key(|(after, _)| *after)
        .map(|(after, spec)| (spec, after))
}

/// Offsets in `buf` where a tool name could open a hand-written call, as
/// `(start of the call syntax, end of the name)`. Unlike [`next_name`] this is
/// used while streaming, so it only accepts the unambiguous positions: the start
/// of the output, the start of a line, after `!`, or after `<function=`.
fn call_starts(buf: &str, specs: &[ToolSpec]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for spec in specs {
        for (i, _) in buf.match_indices(&spec.name) {
            let before = &buf[..i];
            let start = if i == 0 || before.ends_with('\n') {
                Some(i)
            } else if before.ends_with('!') {
                Some(i - 1)
            } else if before.ends_with(FN_TAG) {
                Some(i - FN_TAG.len())
            } else {
                None
            };
            if let Some(start) = start {
                out.push((start, i + spec.name.len()));
            }
        }
    }
    out.sort_unstable();
    out
}

/// Whether the character before byte `i` can be part of an identifier, in which
/// case a tool name found at `i` is really the tail of a longer word.
fn word_char_before(text: &str, i: usize) -> bool {
    text[..i]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// Whether an argument blob follows.
enum Blob {
    Yes,
    No,
    /// The text ends before it can be told apart.
    Unknown,
}

/// Bytes that may sit between a tool name and its arguments: whitespace, the
/// closing `>` of `<function=…>`, a `:`/`=` separator, and a ```json fence.
fn skip_separators(text: &str) -> usize {
    let mut rest = text;
    loop {
        let trimmed = rest
            .trim_start_matches([' ', '\t', '\r', '\n', '>', '=', ':', '`'])
            .trim_start_matches("json");
        if trimmed.len() == rest.len() {
            return text.len() - rest.len();
        }
        rest = trimmed;
    }
}

/// Whether the text after a tool name opens an argument blob.
fn blob_start(text: &str) -> Blob {
    let rest = &text[skip_separators(text)..];
    match rest.chars().next() {
        None => Blob::Unknown,
        Some('{' | '(') => Blob::Yes,
        // A fence info string that is still arriving, e.g. `\n```js`.
        _ if !rest.is_empty() && "json".starts_with(rest) => Blob::Unknown,
        _ => Blob::No,
    }
}

/// Parse the argument blob at the start of `body` — `{…}` or `(…)` — into
/// arguments for `spec`, returning it with the number of bytes consumed.
fn take_blob(spec: &ToolSpec, body: &str) -> Option<(Value, usize)> {
    let (open, close) = match body.chars().next()? {
        '{' => ('{', '}'),
        '(' => ('(', ')'),
        _ => return None,
    };
    let (inner, len) = match balanced_span(body, open, close) {
        Some(end) => {
            // A well-formed JSON object is taken as-is; anything else (bare keys,
            // single quotes, `key=value`, positional values) is parsed leniently.
            if open == '{' {
                if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(&body[..end]) {
                    return Some((value, end));
                }
            }
            (&body[1..end - 1], end)
        }
        // Never closed: the model stopped mid-call, so use what did arrive.
        None => (&body[1..], body.len()),
    };
    // Only a `(…)` argument list may carry positional values; braces standing in
    // for an object must name their arguments.
    let args = parse_pairs(spec, inner, open == '(');
    let named = args.as_object().is_some_and(|m| !m.is_empty());
    // `{a, b}` in prose is a set, not a call: braces with content but no argument
    // of the tool's are not a call at all.
    if open == '{' && !named && !inner.trim().is_empty() {
        return None;
    }
    Some((args, len))
}

/// Parse a comma-separated argument list — `key: value`, `key=value`, or (when
/// `positional` is set) a bare value — into a JSON object.
fn parse_pairs(spec: &ToolSpec, inner: &str, positional: bool) -> Value {
    let mut map = Map::new();
    let mut bare = Vec::new();
    for part in split_top_level(inner) {
        match split_key(part) {
            Some((key, value)) => {
                map.insert(key, parse_scalar(value));
            }
            None => bare.push(parse_scalar(part)),
        }
    }
    // Positional arguments follow the schema's required-parameter order.
    if positional {
        for (name, value) in spec.required.iter().zip(bare) {
            map.entry(name.clone()).or_insert(value);
        }
    }
    Value::Object(map)
}

/// Split `key: value` / `key=value`, if `part` has that shape with a bare or
/// quoted identifier as its key.
fn split_key(part: &str) -> Option<(String, &str)> {
    let mut scan = Scan::default();
    for (i, c) in part.char_indices() {
        if scan.consume(c) {
            continue;
        }
        if matches!(c, '=' | ':') && scan.depth == 0 {
            let key = part[..i].trim().trim_matches(['"', '\'']);
            let is_ident = !key.is_empty() && key.chars().all(|c| c.is_alphanumeric() || c == '_');
            return is_ident.then(|| (key.to_string(), &part[i + c.len_utf8()..]));
        }
    }
    None
}

/// Parse one argument value: JSON if possible, otherwise a Python-ish literal
/// (single-quoted string, `True`/`False`/`None`) or a bare string.
fn parse_scalar(text: &str) -> Value {
    let text = text.trim();
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return value;
    }
    match text {
        "True" => Value::Bool(true),
        "False" => Value::Bool(false),
        "None" | "null" => Value::Null,
        _ => {
            let unquoted = text
                .strip_prefix('\'')
                .and_then(|r| r.strip_suffix('\''))
                .unwrap_or(text);
            Value::String(unquoted.to_string())
        }
    }
}

/// Split on commas that are outside strings and nested brackets.
fn split_top_level(inner: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut scan = Scan::default();
    let mut start = 0;
    for (i, c) in inner.char_indices() {
        if scan.consume(c) {
            continue;
        }
        if c == ',' && scan.depth == 0 {
            parts.push(&inner[start..i]);
            start = i + c.len_utf8();
        }
    }
    parts.push(&inner[start..]);
    parts
        .into_iter()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect()
}

/// Byte offset just past the delimiter matching the `open` at the start of `s`,
/// or `None` if it is never closed. Delimiters inside strings are ignored.
fn balanced_span(s: &str, open: char, close: char) -> Option<usize> {
    let mut scan = Scan::default();
    let mut depth = 0usize;
    for (i, c) in s.char_indices() {
        if scan.consume(c) {
            continue;
        }
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(i + c.len_utf8());
            }
        }
    }
    None
}

/// Tracks string literals and bracket nesting while scanning argument text, so
/// separators inside quotes or nested structures are not mistaken for real ones.
#[derive(Default)]
struct Scan {
    quote: Option<char>,
    escaped: bool,
    depth: i32,
}

impl Scan {
    /// Update the state for `c`; returns true when `c` is inside a string (and
    /// therefore not a separator the caller should act on).
    fn consume(&mut self, c: char) -> bool {
        if let Some(q) = self.quote {
            if self.escaped {
                self.escaped = false;
            } else if c == '\\' {
                self.escaped = true;
            } else if c == q {
                self.quote = None;
            }
            return true;
        }
        match c {
            '"' | '\'' => {
                self.quote = Some(c);
                return true;
            }
            '{' | '[' | '(' => self.depth += 1,
            '}' | ']' | ')' => self.depth -= 1,
            _ => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tools() -> Vec<Tool> {
        vec![
            Tool::function(
                "calculate",
                "",
                json!({
                    "type": "object",
                    "properties": { "expression": { "type": "string" } },
                    "required": ["expression"]
                }),
            ),
            Tool::function(
                "search_wikipedia",
                "",
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "lang": { "type": "string" },
                        "limit": { "type": "integer" }
                    },
                    "required": ["query"]
                }),
            ),
        ]
    }

    fn specs() -> Vec<ToolSpec> {
        tools().iter().map(ToolSpec::new).collect()
    }

    fn recover(text: &str) -> Vec<ToolCall> {
        recover_tool_calls(text, &specs())
    }

    /// Feed `chunks` through a gate and return (emitted text, content, calls).
    fn run(chunks: &[&str]) -> (String, String, Vec<ToolCall>) {
        let mut shown = String::new();
        let mut gate = ToolCallGate::new(&tools());
        {
            let mut on_token = |t: &str| shown.push_str(t);
            for c in chunks {
                gate.feed(c, &mut on_token);
            }
        }
        let mut on_token = |t: &str| shown.push_str(t);
        let (content, calls) = gate.finish(Vec::new(), &mut on_token);
        (shown, content, calls)
    }

    #[test]
    fn recovers_bare_json_object() {
        let calls = recover(r#"{"name": "calculate", "arguments": {"expression": "1 + 3"}}"#);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "calculate");
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1 + 3"}"#);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].kind, "function");
    }

    #[test]
    fn recovers_string_arguments_and_parameters_alias() {
        let calls = recover(r#"{"name": "calculate", "parameters": "{\"expression\":\"2*2\"}"}"#);
        assert_eq!(calls[0].function.arguments, r#"{"expression":"2*2"}"#);
    }

    #[test]
    fn recovers_multiple_tagged_calls() {
        let text = "<tool_call>{\"name\":\"calculate\",\"arguments\":{}}</tool_call>\n\
                    <tool_call>{\"name\":\"search_wikipedia\",\"arguments\":{\"query\":\"x\"}}</tool_call>";
        let calls = recover(text);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].function.name, "search_wikipedia");
        assert_eq!(calls[1].id, "call_2");
    }

    #[test]
    fn recovers_unterminated_tag() {
        let calls =
            recover("<tool_call>\n{\"name\":\"calculate\",\"arguments\":{\"expression\":\"1+1\"}}");
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn recovers_fenced_and_mistral_forms() {
        let fenced = recover("```json\n{\"name\":\"calculate\",\"arguments\":{}}\n```");
        assert_eq!(fenced.len(), 1);
        let mistral =
            recover(r#"[TOOL_CALLS] [{"name": "calculate", "arguments": {"expression": "1+3"}}]"#);
        assert_eq!(mistral.len(), 1);
    }

    #[test]
    fn recovers_openai_wrapper_and_envelope() {
        let calls = recover(
            r#"{"tool_calls":[{"id":"abc","type":"function","function":{"name":"calculate","arguments":"{}"}}]}"#,
        );
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "abc");
        assert_eq!(calls[0].function.name, "calculate");
    }

    #[test]
    fn recovers_python_style_call() {
        let calls = recover(r#"calculate(expression="1 + 3")"#);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "calculate");
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1 + 3"}"#);

        // Single quotes, a positional argument, and the Llama-3.1 wrapper.
        assert_eq!(
            recover("search_wikipedia(query='Ada Lovelace', limit=3)")[0]
                .function
                .arguments,
            r#"{"limit":3,"query":"Ada Lovelace"}"#
        );
        assert_eq!(
            recover(r#"calculate("2 * 21")"#)[0].function.arguments,
            r#"{"expression":"2 * 21"}"#
        );
        assert_eq!(
            recover(r#"<function=calculate>{"expression": "1 + 3"}"#)[0]
                .function
                .arguments,
            r#"{"expression":"1 + 3"}"#
        );
    }

    #[test]
    fn recovers_bang_prefixed_call_with_bare_keys() {
        // The form seen from llama.cpp without --jinja: no JSON quoting, and a
        // parameter name the model invented (the schema has only `expression`).
        let calls = recover(r#"!calculate{expr: "1 + 3"}"#);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "calculate");
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1 + 3"}"#);
    }

    #[test]
    fn recovers_name_followed_by_fenced_json() {
        let calls = recover("calculate\n```json\n{\"expression\": \"1 + 3\"}\n```");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1 + 3"}"#);
    }

    #[test]
    fn recovers_arguments_without_a_name_via_the_schema() {
        // llama.cpp --jinja with an unrecognized tool format streams only the
        // arguments; the keys identify the tool unambiguously.
        let calls = recover(r#"{"expression": "1 + 3"}"#);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "calculate");
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1 + 3"}"#);

        let search = recover(r#"{"query": "Ada Lovelace", "limit": 5}"#);
        assert_eq!(search[0].function.name, "search_wikipedia");
    }

    #[test]
    fn ignores_nameless_json_that_fits_no_tool_uniquely() {
        // Unknown key, missing required key, and (with `lang` alone) a key that
        // is not enough to identify the tool.
        assert!(recover(r#"{"answer": 4}"#).is_empty());
        assert!(recover(r#"{"limit": 5}"#).is_empty());
        assert!(recover(r#"{}"#).is_empty());
    }

    #[test]
    fn ignores_json_that_names_no_known_tool() {
        assert!(recover(r#"{"name": "Ada Lovelace"}"#).is_empty());
        assert!(recover("not json at all").is_empty());
        assert!(recover_tool_calls(r#"{"name":"calculate"}"#, &[]).is_empty());
    }

    #[test]
    fn gate_withholds_a_text_encoded_call() {
        let (shown, content, calls) = run(&[
            r#"{"name": "calc"#,
            r#"ulate", "arguments": {"expression": "1 + 3"}}"#,
        ]);
        assert_eq!(shown, "", "the JSON must never be shown as an answer");
        assert_eq!(content, "");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1 + 3"}"#);
    }

    #[test]
    fn gate_withholds_a_python_style_call() {
        let (shown, content, calls) = run(&["calcul", "ate(expres", "sion=\"1 + 3\")"]);
        assert_eq!(shown, "");
        assert_eq!(content, "");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1 + 3"}"#);
    }

    #[test]
    fn gate_withholds_a_bang_prefixed_call() {
        let (shown, _, calls) = run(&["!calculate{expr: ", "\"1 + 3\"}"]);
        assert_eq!(shown, "");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1 + 3"}"#);
    }

    #[test]
    fn gate_withholds_nameless_arguments() {
        let (shown, content, calls) = run(&["{\"expression\":", " \"1 + 3\"}"]);
        assert_eq!(shown, "");
        assert_eq!(content, "");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "calculate");
    }

    #[test]
    fn gate_streams_prose_unchanged() {
        let (shown, content, calls) = run(&["Ada ", "Lovelace wrote ", "the first algorithm."]);
        assert_eq!(shown, "Ada Lovelace wrote the first algorithm.");
        assert_eq!(content, shown);
        assert!(calls.is_empty());
    }

    #[test]
    fn gate_streams_prose_that_mentions_a_tool_name() {
        let (shown, content, calls) = run(&[
            "calculate the sum yourself.\n",
            "search_wikipedia is a tool, not a sentence.",
        ]);
        assert_eq!(
            shown,
            "calculate the sum yourself.\nsearch_wikipedia is a tool, not a sentence."
        );
        assert_eq!(content, shown);
        assert!(calls.is_empty());
    }

    #[test]
    fn gate_releases_a_brace_group_that_names_no_argument() {
        // Withheld because a tool name opens the line, but `{a, b}` is a set: it
        // has no `key: value` pair, so it is not a call and must be shown.
        let (shown, content, calls) = run(&["Sets:\n", "calculate: {a, b} has two elements."]);
        assert_eq!(shown, "Sets:\ncalculate: {a, b} has two elements.");
        assert_eq!(content, shown);
        assert!(calls.is_empty());
    }

    #[test]
    fn gate_recovers_a_call_after_prose() {
        let (shown, _, calls) = run(&[
            "Let me compute that.\n",
            "{\"name\":\"calculate\",\"arguments\":{\"expression\":\"1+3\"}}",
        ]);
        assert_eq!(shown, "Let me compute that.\n");
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn gate_recovers_a_named_call_after_prose() {
        let (shown, _, calls) = run(&["Let me compute that.\n", "calculate(expression=\"1+3\")"]);
        assert_eq!(shown, "Let me compute that.\n");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1+3"}"#);
    }

    #[test]
    fn gate_releases_withheld_text_that_is_not_a_call() {
        let (shown, content, calls) = run(&["{\"name\": \"Ada\"}", " is not a tool call"]);
        assert_eq!(shown, "{\"name\": \"Ada\"} is not a tool call");
        assert_eq!(content, shown);
        assert!(calls.is_empty());
    }

    #[test]
    fn gate_does_not_withhold_a_normal_code_block() {
        let (shown, _, calls) = run(&["```", "rust\nfn ", "main() {}\n```"]);
        assert_eq!(shown, "```rust\nfn main() {}\n```");
        assert!(calls.is_empty());
    }

    #[test]
    fn gate_keeps_braces_inside_prose() {
        // A brace that is not at the start of a line must not stop the stream.
        let (shown, _, calls) = run(&["The set {a, b} has two elements."]);
        assert_eq!(shown, "The set {a, b} has two elements.");
        assert!(calls.is_empty());
    }

    #[test]
    fn gate_is_transparent_without_tools() {
        let mut shown = String::new();
        let mut gate = ToolCallGate::new(&[]);
        {
            let mut on_token = |t: &str| shown.push_str(t);
            gate.feed(r#"{"name":"calculate","arguments":{}}"#, &mut on_token);
        }
        let mut on_token = |t: &str| shown.push_str(t);
        let (content, calls) = gate.finish(Vec::new(), &mut on_token);
        assert_eq!(shown, r#"{"name":"calculate","arguments":{}}"#);
        assert_eq!(content, shown);
        assert!(calls.is_empty());
    }

    #[test]
    fn gate_prefers_backend_reported_calls() {
        let mut shown = String::new();
        let mut gate = ToolCallGate::new(&tools());
        {
            let mut on_token = |t: &str| shown.push_str(t);
            gate.feed(r#"{"name":"calculate","arguments":{}}"#, &mut on_token);
        }
        let streamed = vec![ToolCall {
            id: "x".to_string(),
            kind: "function".to_string(),
            function: FunctionCall {
                name: "search_wikipedia".to_string(),
                arguments: "{}".to_string(),
            },
        }];
        let mut on_token = |t: &str| shown.push_str(t);
        let (content, calls) = gate.finish(streamed, &mut on_token);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "search_wikipedia");
        // The withheld text was not a recovered call, so it stays as answer text.
        assert_eq!(content, r#"{"name":"calculate","arguments":{}}"#);
        assert_eq!(shown, content);
    }
}
