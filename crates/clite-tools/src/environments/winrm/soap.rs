//! WS-Management (WinRM remote shell) SOAP messages and response parsing.
//!
//! Message layout follows pywinrm (`winrm/protocol.py`) and MS-WSMV. Responses are
//! parsed into a flat element list, so hostile nesting cannot exhaust the stack, and
//! elements are matched by local name plus namespace, never by prefix.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use quick_xml::XmlVersion;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

/// SOAP 1.2 envelope namespace.
pub const NS_SOAP: &str = "http://www.w3.org/2003/05/soap-envelope";
/// WS-Addressing namespace.
pub const NS_ADDRESSING: &str = "http://schemas.xmlsoap.org/ws/2004/08/addressing";
/// DMTF WS-Management namespace.
pub const NS_WSMAN: &str = "http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd";
/// Microsoft WS-Management extensions namespace.
pub const NS_WSMAN_MS: &str = "http://schemas.microsoft.com/wbem/wsman/1/wsman.xsd";
/// Windows remote shell namespace.
pub const NS_SHELL: &str = "http://schemas.microsoft.com/wbem/wsman/1/windows/shell";
/// WSManFault detail namespace.
pub const NS_WSMAN_FAULT: &str = "http://schemas.microsoft.com/wbem/wsman/1/wsmanfault";
/// PowerShell CLIXML namespace.
pub const NS_CLIXML: &str = "http://schemas.microsoft.com/powershell/2004/04";

/// ResourceURI of the cmd shell.
pub const RESOURCE_URI_CMD: &str = "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/cmd";
/// WS-Transfer Create action.
pub const ACTION_CREATE: &str = "http://schemas.xmlsoap.org/ws/2004/09/transfer/Create";
/// WS-Transfer Delete action.
pub const ACTION_DELETE: &str = "http://schemas.xmlsoap.org/ws/2004/09/transfer/Delete";
/// Shell Command action.
pub const ACTION_COMMAND: &str = "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/Command";
/// Shell Send action.
pub const ACTION_SEND: &str = "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/Send";
/// Shell Receive action.
pub const ACTION_RECEIVE: &str = "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/Receive";
/// Shell Signal action.
pub const ACTION_SIGNAL: &str = "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/Signal";
/// Signal code that terminates a command.
pub const SIGNAL_TERMINATE: &str = "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/signal/terminate";
/// Signal code that sends Ctrl+C to a command.
pub const SIGNAL_CTRL_C: &str = "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/signal/ctrl_c";
/// Suffix of the CommandState State URI once the command has finished.
pub const COMMAND_STATE_DONE: &str = "CommandState/Done";
/// WSManFault code for an expired OperationTimeout (0x80338029).
pub const WSMAN_OPERATION_TIMEOUT: u32 = 2_150_858_793;
/// `Fault::code` used when a response cannot be parsed or lacks a required element.
pub const INVALID_RESPONSE: &str = "InvalidResponse";

/// Deepest element nesting accepted when parsing (quick-xml counts levels in a `u16`).
const MAX_DEPTH: usize = 512;

const ANONYMOUS: &str = "http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous";

/// Fields shared by every request header.
#[derive(Debug, Clone)]
pub struct Header<'a> {
    /// Endpoint URL, e.g. `https://host:5986/wsman`.
    pub endpoint: &'a str,
    /// Message id, `uuid:...`; see [`new_message_id`].
    pub message_id: String,
    /// WS-Management OperationTimeout in seconds.
    pub operation_timeout_secs: u64,
    /// MaxEnvelopeSize in bytes (153600 by default).
    pub max_envelope_size: u32,
    /// Locale, e.g. `en-US`.
    pub locale: &'a str,
}

/// Default MaxEnvelopeSize in bytes.
pub const DEFAULT_MAX_ENVELOPE_SIZE: u32 = 153_600;

/// Fresh `uuid:`-prefixed message id (upper-case, like pywinrm).
pub fn new_message_id() -> String {
    format!("uuid:{}", uuid::Uuid::new_v4().as_hyphenated().to_string().to_uppercase())
}

/// Signal sent to a running command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Terminate the command (used before deleting it).
    Terminate,
    /// Deliver Ctrl+C.
    CtrlC,
}

impl Signal {
    /// Signal code URI.
    pub fn code(self) -> &'static str {
        match self {
            Signal::Terminate => SIGNAL_TERMINATE,
            Signal::CtrlC => SIGNAL_CTRL_C,
        }
    }
}

/// Create a cmd shell with stdin input and stdout/stderr output.
pub fn create_shell(
    h: &Header,
    working_directory: Option<&str>,
    codepage: u32,
    idle_timeout_secs: Option<u64>,
) -> String {
    let options = options(&[("WINRS_NOPROFILE", "FALSE"), ("WINRS_CODEPAGE", &codepage.to_string())]);
    let mut body = String::from(
        "<rsp:Shell><rsp:InputStreams>stdin</rsp:InputStreams>\
         <rsp:OutputStreams>stdout stderr</rsp:OutputStreams>",
    );
    if let Some(dir) = working_directory {
        body.push_str(&format!("<rsp:WorkingDirectory>{}</rsp:WorkingDirectory>", escape(dir)));
    }
    if let Some(secs) = idle_timeout_secs {
        body.push_str(&format!("<rsp:IdleTimeOut>{}</rsp:IdleTimeOut>", duration(secs)));
    }
    body.push_str("</rsp:Shell>");
    envelope(h, ACTION_CREATE, None, &options, &body)
}

/// Start `program` in the shell; arguments are joined with single spaces, as pywinrm does.
pub fn command(
    h: &Header,
    shell_id: &str,
    program: &str,
    arguments: &[String],
    console_mode_stdin: bool,
) -> String {
    let console = if console_mode_stdin { "TRUE" } else { "FALSE" };
    let options = options(&[("WINRS_CONSOLEMODE_STDIN", console), ("WINRS_SKIP_CMD_SHELL", "FALSE")]);
    let mut body = format!("<rsp:CommandLine><rsp:Command>{}</rsp:Command>", escape(program));
    if !arguments.is_empty() {
        body.push_str(&format!("<rsp:Arguments>{}</rsp:Arguments>", escape(&arguments.join(" "))));
    }
    body.push_str("</rsp:CommandLine>");
    envelope(h, ACTION_COMMAND, Some(shell_id), &options, &body)
}

/// Send `data` to the command's stdin; `end` closes the stream.
pub fn send(h: &Header, shell_id: &str, command_id: &str, data: &[u8], end: bool) -> String {
    let end_attr = if end { " End=\"true\"" } else { "" };
    let body = format!(
        "<rsp:Send><rsp:Stream Name=\"stdin\" CommandId=\"{}\"{end_attr}>{}</rsp:Stream></rsp:Send>",
        escape(command_id),
        BASE64.encode(data)
    );
    envelope(h, ACTION_SEND, Some(shell_id), "", &body)
}

/// Poll the command's stdout and stderr.
pub fn receive(h: &Header, shell_id: &str, command_id: &str) -> String {
    let options = options(&[("WSMAN_CMDSHELL_OPTION_KEEPALIVE", "TRUE")]);
    let body = format!(
        "<rsp:Receive><rsp:DesiredStream CommandId=\"{}\">stdout stderr</rsp:DesiredStream></rsp:Receive>",
        escape(command_id)
    );
    envelope(h, ACTION_RECEIVE, Some(shell_id), &options, &body)
}

/// Send `signal` to the command.
pub fn signal(h: &Header, shell_id: &str, command_id: &str, signal: Signal) -> String {
    let body = format!(
        "<rsp:Signal CommandId=\"{}\"><rsp:Code>{}</rsp:Code></rsp:Signal>",
        escape(command_id),
        signal.code()
    );
    envelope(h, ACTION_SIGNAL, Some(shell_id), "", &body)
}

/// Delete the shell.
pub fn delete_shell(h: &Header, shell_id: &str) -> String {
    envelope(h, ACTION_DELETE, Some(shell_id), "", "")
}

fn duration(secs: u64) -> String {
    format!("PT{secs}.000S")
}

fn options(opts: &[(&str, &str)]) -> String {
    let mut out = String::from("<w:OptionSet>");
    for (name, value) in opts {
        out.push_str(&format!("<w:Option Name=\"{}\">{}</w:Option>", escape(name), escape(value)));
    }
    out.push_str("</w:OptionSet>");
    out
}

fn envelope(h: &Header, action: &str, shell_id: Option<&str>, options: &str, body: &str) -> String {
    let selector = shell_id
        .map(|id| {
            format!("<w:SelectorSet><w:Selector Name=\"ShellId\">{}</w:Selector></w:SelectorSet>", escape(id))
        })
        .unwrap_or_default();
    let body = if body.is_empty() { "<s:Body/>".to_string() } else { format!("<s:Body>{body}</s:Body>") };
    let locale = escape(h.locale);
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:a=\"{NS_ADDRESSING}\" xmlns:w=\"{NS_WSMAN}\" \
         xmlns:p=\"{NS_WSMAN_MS}\" xmlns:rsp=\"{NS_SHELL}\">\
         <s:Header>\
         <a:To>{to}</a:To>\
         <a:ReplyTo><a:Address s:mustUnderstand=\"true\">{ANONYMOUS}</a:Address></a:ReplyTo>\
         <w:MaxEnvelopeSize s:mustUnderstand=\"true\">{max}</w:MaxEnvelopeSize>\
         <a:MessageID>{id}</a:MessageID>\
         <w:Locale xml:lang=\"{locale}\" s:mustUnderstand=\"false\"/>\
         <p:DataLocale xml:lang=\"{locale}\" s:mustUnderstand=\"false\"/>\
         <w:OperationTimeout>{timeout}</w:OperationTimeout>\
         <w:ResourceURI s:mustUnderstand=\"true\">{RESOURCE_URI_CMD}</w:ResourceURI>\
         <a:Action s:mustUnderstand=\"true\">{action}</a:Action>\
         {selector}{options}\
         </s:Header>{body}</s:Envelope>",
        to = escape(h.endpoint),
        max = h.max_envelope_size,
        id = escape(&h.message_id),
        timeout = duration(h.operation_timeout_secs),
    )
}

/// XML-escape text for element content and attributes.
///
/// `\t`, `\n` and `\r` become character references so neither line-end nor attribute
/// normalization alters them; characters XML 1.0 forbids become U+FFFD.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            c if is_xml_char(c) => out.push(c),
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

fn is_xml_char(c: char) -> bool {
    matches!(c, '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..)
}

/// A SOAP fault, or a response this module could not understand.
#[derive(Debug, Clone, PartialEq)]
pub struct Fault {
    /// Fault subcode if present (e.g. `w:TimedOut`), else the code; [`INVALID_RESPONSE`] for bad replies.
    pub code: String,
    /// `Code` attribute of the WSManFault detail.
    pub wsman_code: Option<u32>,
    /// WSManFault message, else the SOAP reason text.
    pub message: String,
}

impl Fault {
    fn invalid(message: impl Into<String>) -> Self {
        Fault { code: INVALID_RESPONSE.to_string(), wsman_code: None, message: message.into() }
    }

    /// True when the server gave up waiting for output (OperationTimeout); poll again.
    pub fn is_operation_timeout(&self) -> bool {
        self.wsman_code == Some(WSMAN_OPERATION_TIMEOUT)
            || self.code.rsplit(':').next().is_some_and(|local| local == "TimedOut")
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WinRM fault {}", self.code)?;
        if let Some(code) = self.wsman_code {
            write!(f, " (wsman {code})")?;
        }
        if !self.message.is_empty() {
            write!(f, ": {}", self.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for Fault {}

/// Err when the response is a SOAP fault or is not a SOAP envelope at all.
pub fn check(xml: &str) -> Result<(), Fault> {
    parse_response(xml).map(|_| ())
}

/// Shell id from a Create response (`rsp:ShellId`, else the `ShellId` selector).
pub fn parse_shell_id(xml: &str) -> Result<String, Fault> {
    let doc = parse_response(xml)?;
    let found = doc
        .find(0, NS_SHELL, "ShellId")
        .or_else(|| doc.find_all(0, NS_WSMAN, "Selector").find(|&i| doc.attr(i, "Name") == Some("ShellId")))
        .map(|i| doc.own_text(i).trim().to_string())
        .filter(|s| !s.is_empty());
    found.ok_or_else(|| Fault::invalid("response has no ShellId"))
}

/// Command id from a Command response.
pub fn parse_command_id(xml: &str) -> Result<String, Fault> {
    let doc = parse_response(xml)?;
    doc.find(0, NS_SHELL, "CommandId")
        .map(|i| doc.own_text(i).trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Fault::invalid("response has no CommandId"))
}

/// Output gathered from one Receive response.
#[derive(Debug, Default, PartialEq)]
pub struct Received {
    /// Decoded stdout bytes, in order.
    pub stdout: Vec<u8>,
    /// Decoded stderr bytes, in order.
    pub stderr: Vec<u8>,
    /// Command reached the Done state.
    pub done: bool,
    /// Exit code, when done and reported; DWORDs above `i32::MAX` wrap to negative.
    pub exit_code: Option<i32>,
}

/// Parse a Receive response: concatenate stdout/stderr streams, read CommandState.
pub fn parse_receive(xml: &str) -> Result<Received, Fault> {
    let doc = parse_response(xml)?;
    let mut out = Received::default();
    let mut clean = String::new();
    for i in doc.find_all(0, NS_SHELL, "Stream") {
        let target = match doc.attr(i, "Name") {
            Some("stdout") => &mut out.stdout,
            Some("stderr") => &mut out.stderr,
            _ => continue,
        };
        clean.clear();
        clean.extend(doc.own_text(i).chars().filter(|c| !c.is_ascii_whitespace()));
        if clean.is_empty() {
            continue;
        }
        let bytes =
            BASE64.decode(clean.as_bytes()).map_err(|e| Fault::invalid(format!("bad base64 stream: {e}")))?;
        target.extend_from_slice(&bytes);
    }
    if let Some(state) = doc.find(0, NS_SHELL, "CommandState") {
        out.done = doc.attr(state, "State").is_some_and(|s| s.ends_with(COMMAND_STATE_DONE));
        if out.done
            && let Some(code) = doc.find(state, NS_SHELL, "ExitCode")
        {
            out.exit_code = Some(parse_exit_code(doc.own_text(code).trim())?);
        }
    }
    Ok(out)
}

fn parse_exit_code(text: &str) -> Result<i32, Fault> {
    if let Ok(v) = text.parse::<i32>() {
        return Ok(v);
    }
    // Windows exit codes are DWORDs; keep their bit pattern.
    text.parse::<u32>()
        .map(|v| i32::from_ne_bytes(v.to_ne_bytes()))
        .map_err(|_| Fault::invalid(format!("bad ExitCode {text:?}")))
}

/// Strip PowerShell's "#< CLIXML" serialization from stderr: keep the text of <S S="Error"> elements, decode _xHHHH_ escapes (e.g. _x000D__x000A_ -> CRLF) and XML entities; text that is not CLIXML is returned unchanged.
///
/// CLIXML that holds no error records (only progress) yields an empty string; CLIXML
/// that fails to parse is returned unchanged.
pub fn clean_clixml(stderr: &str) -> String {
    const MARKER: &str = "#< CLIXML";
    let Some(rest) = stderr.trim_start().strip_prefix(MARKER) else {
        return stderr.to_string();
    };
    // Output split across Receive calls can carry several blobs, each with its own
    // marker; a literal "<" cannot occur in CLIXML text, so the markers are safe to drop.
    let Ok(doc) = Doc::parse(&rest.replace(MARKER, ""), true) else {
        return stderr.to_string();
    };
    let mut out = String::new();
    for i in 0..doc.nodes.len() {
        let node = &doc.nodes[i];
        if node.local == "S"
            && node.ns.as_deref().is_none_or(|ns| ns == NS_CLIXML)
            && doc.attr(i, "S") == Some("Error")
        {
            out.push_str(&decode_clixml_escapes(doc.own_text(i)));
        }
    }
    out
}

/// Decode `_xHHHH_` UTF-16 escapes; surrogate pairs combine, lone surrogates become U+FFFD.
fn decode_clixml_escapes(text: &str) -> String {
    fn escape_at(s: &str) -> Option<u16> {
        let b = s.as_bytes();
        if b.len() >= 7 && b[0] == b'_' && b[1] == b'x' && b[6] == b'_' {
            let hex = s.get(2..6)?;
            if hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                return u16::from_str_radix(hex, 16).ok();
            }
        }
        None
    }
    let mut out = String::with_capacity(text.len());
    let mut units: Vec<u16> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(unit) = escape_at(rest) {
            units.push(unit);
            rest = &rest[7..];
            continue;
        }
        if !units.is_empty() {
            out.extend(char::decode_utf16(units.drain(..)).map(|r| r.unwrap_or('\u{FFFD}')));
        }
        let ch = rest.chars().next().unwrap_or_default();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out.extend(char::decode_utf16(units.drain(..)).map(|r| r.unwrap_or('\u{FFFD}')));
    out
}

/// Parse a response envelope and turn a SOAP Fault into `Err`.
fn parse_response(xml: &str) -> Result<Doc, Fault> {
    let doc = Doc::parse(xml, false).map_err(|e| Fault::invalid(format!("malformed XML: {e}")))?;
    if !doc.is(0, NS_SOAP, "Envelope") {
        return Err(Fault::invalid("response is not a SOAP envelope"));
    }
    match doc.find(0, NS_SOAP, "Fault") {
        Some(fault) => Err(doc.fault(fault)),
        None => Ok(doc),
    }
}

#[derive(Debug)]
struct Node {
    ns: Option<String>,
    local: String,
    attrs: Vec<(String, String)>,
    depth: usize,
    /// Text directly inside this element (not in children).
    own_text: String,
}

/// Elements in document order (pre-order), so a subtree is a contiguous range.
#[derive(Debug, Default)]
struct Doc {
    nodes: Vec<Node>,
    /// Text chunks in document order, each tagged with its innermost element.
    texts: Vec<(usize, String)>,
}

impl Doc {
    /// Parse a whole document. `fragments` allows several top-level elements and
    /// ignores top-level text (concatenated CLIXML blobs).
    fn parse(xml: &str, fragments: bool) -> Result<Doc, String> {
        let mut reader = NsReader::from_str(xml);
        let mut doc = Doc::default();
        let mut stack: Vec<usize> = Vec::new();
        let mut roots = 0usize;
        loop {
            let (resolved, event) = reader.read_resolved_event().map_err(|e| e.to_string())?;
            let ns = match resolved {
                ResolveResult::Bound(ns) => Some(String::from_utf8_lossy(ns.as_ref()).into_owned()),
                ResolveResult::Unbound => None,
                ResolveResult::Unknown(p) => {
                    return Err(format!("unknown namespace prefix {:?}", String::from_utf8_lossy(&p)));
                }
            };
            match event {
                Event::Start(e) | Event::Empty(e) if stack.is_empty() && roots > 0 && !fragments => {
                    return Err(format!(
                        "second root element {:?}",
                        String::from_utf8_lossy(e.name().as_ref())
                    ));
                }
                Event::Start(_) if stack.len() >= MAX_DEPTH => {
                    return Err(format!("elements nested deeper than {MAX_DEPTH}"));
                }
                Event::Start(e) => {
                    let idx = doc.push(ns, &e, stack.len())?;
                    if stack.is_empty() {
                        roots += 1;
                    }
                    stack.push(idx);
                }
                Event::Empty(e) => {
                    doc.push(ns, &e, stack.len())?;
                    if stack.is_empty() {
                        roots += 1;
                    }
                }
                Event::End(_) => {
                    stack.pop();
                }
                Event::Text(t) => {
                    let text = t.xml10_content().map_err(|e| e.to_string())?;
                    doc.add_text(&stack, &text, fragments)?;
                }
                Event::CData(t) => {
                    let text = t.decode().map_err(|e| e.to_string())?;
                    doc.add_text(&stack, &text, fragments)?;
                }
                Event::GeneralRef(r) => {
                    let text = match r.resolve_char_ref().map_err(|e| e.to_string())? {
                        Some(c) => c.to_string(),
                        None => {
                            let name = r.decode().map_err(|e| e.to_string())?;
                            resolve_predefined_entity(&name)
                                .ok_or_else(|| format!("unknown entity &{name};"))?
                                .to_string()
                        }
                    };
                    doc.add_text(&stack, &text, fragments)?;
                }
                Event::Eof => break,
                Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => {}
            }
        }
        if !stack.is_empty() {
            return Err("unclosed element".to_string());
        }
        if doc.nodes.is_empty() {
            return Err("no root element".to_string());
        }
        Ok(doc)
    }

    fn push(&mut self, ns: Option<String>, e: &BytesStart, depth: usize) -> Result<usize, String> {
        let mut attrs = Vec::new();
        for attr in e.attributes() {
            let attr = attr.map_err(|e| e.to_string())?;
            let key = attr.key.as_ref();
            if key == b"xmlns" || key.starts_with(b"xmlns:") {
                continue;
            }
            let local = String::from_utf8_lossy(attr.key.local_name().as_ref()).into_owned();
            let value = attr.normalized_value(XmlVersion::Implicit1_0).map_err(|e| e.to_string())?;
            attrs.push((local, value.into_owned()));
        }
        let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
        self.nodes.push(Node { ns, local, attrs, depth, own_text: String::new() });
        Ok(self.nodes.len() - 1)
    }

    fn add_text(&mut self, stack: &[usize], text: &str, fragments: bool) -> Result<(), String> {
        match stack.last() {
            Some(&i) => {
                self.nodes[i].own_text.push_str(text);
                self.texts.push((i, text.to_string()));
                Ok(())
            }
            None if fragments || text.trim().is_empty() => Ok(()),
            None => Err("text outside the root element".to_string()),
        }
    }

    fn is(&self, i: usize, ns: &str, local: &str) -> bool {
        let n = &self.nodes[i];
        n.local == local && n.ns.as_deref() == Some(ns)
    }

    /// Index one past the end of node `i`'s subtree.
    fn subtree_end(&self, i: usize) -> usize {
        let depth = self.nodes[i].depth;
        self.nodes[i + 1..].iter().position(|n| n.depth <= depth).map_or(self.nodes.len(), |p| i + 1 + p)
    }

    /// Descendants of `i` (not `i` itself) with this namespace and local name.
    fn find_all<'s>(&'s self, i: usize, ns: &'s str, local: &'s str) -> impl Iterator<Item = usize> + 's {
        (i + 1..self.subtree_end(i)).filter(move |&j| self.is(j, ns, local))
    }

    fn find(&self, i: usize, ns: &str, local: &str) -> Option<usize> {
        self.find_all(i, ns, local).next()
    }

    fn attr(&self, i: usize, name: &str) -> Option<&str> {
        self.nodes[i].attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// Text directly inside node `i`; children's text is ignored.
    fn own_text(&self, i: usize) -> &str {
        &self.nodes[i].own_text
    }

    /// All text inside node `i`, descendants included, in document order.
    fn text(&self, i: usize) -> String {
        let end = self.subtree_end(i);
        self.texts.iter().filter(|(n, _)| (i..end).contains(n)).map(|(_, t)| t.as_str()).collect()
    }

    fn fault(&self, fault: usize) -> Fault {
        let value_of = |parent: Option<usize>| {
            parent.and_then(|p| self.find(p, NS_SOAP, "Value")).map(|v| self.text(v).trim().to_string())
        };
        let code_el = self.find(fault, NS_SOAP, "Code");
        let subcode = value_of(code_el.and_then(|c| self.find(c, NS_SOAP, "Subcode")));
        let code = subcode.or_else(|| value_of(code_el)).filter(|c| !c.is_empty()).unwrap_or_default();
        let detail = self.find(fault, NS_WSMAN_FAULT, "WSManFault");
        let wsman_code = detail.and_then(|d| self.attr(d, "Code")).and_then(|c| c.trim().parse().ok());
        let squash = |s: String| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let message = detail
            .and_then(|d| self.find(d, NS_WSMAN_FAULT, "Message"))
            .map(|m| squash(self.text(m)))
            .filter(|m| !m.is_empty())
            .or_else(|| {
                self.find(fault, NS_SOAP, "Reason")
                    .and_then(|r| self.find(r, NS_SOAP, "Text"))
                    .map(|t| squash(self.text(t)))
            })
            .unwrap_or_default();
        Fault { code, wsman_code, message }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHELL_ID: &str = "11C9A3C6-BE73-4B11-9D1B-7E4E1A9E0B2C";
    const COMMAND_ID: &str = "6B0C9F2E-4B0B-4B6E-9A8E-3F1F2D8C7A10";

    fn header() -> Header<'static> {
        Header {
            endpoint: "https://win.example:5986/wsman",
            message_id: "uuid:0AB58087-C2C3-0005-0000-000000010000".to_string(),
            operation_timeout_secs: 20,
            max_envelope_size: DEFAULT_MAX_ENVELOPE_SIZE,
            locale: "en-US",
        }
    }

    /// Parse a built message back and return its tree.
    fn parse_back(xml: &str) -> Doc {
        let doc = Doc::parse(xml, false).unwrap_or_else(|e| panic!("not well-formed: {e}\n{xml}"));
        assert!(doc.is(0, NS_SOAP, "Envelope"));
        doc
    }

    fn header_text(doc: &Doc, ns: &str, local: &str) -> String {
        let hdr = doc.find(0, NS_SOAP, "Header").expect("Header");
        doc.text(doc.find(hdr, ns, local).unwrap_or_else(|| panic!("missing {local}")))
    }

    fn assert_common(xml: &str, action: &str, shell_id: Option<&str>) -> Doc {
        let doc = parse_back(xml);
        assert_eq!(header_text(&doc, NS_ADDRESSING, "Action"), action);
        assert_eq!(header_text(&doc, NS_WSMAN, "ResourceURI"), RESOURCE_URI_CMD);
        assert_eq!(header_text(&doc, NS_ADDRESSING, "To"), "https://win.example:5986/wsman");
        assert_eq!(
            header_text(&doc, NS_ADDRESSING, "MessageID"),
            "uuid:0AB58087-C2C3-0005-0000-000000010000"
        );
        assert_eq!(header_text(&doc, NS_WSMAN, "OperationTimeout"), "PT20.000S");
        assert_eq!(header_text(&doc, NS_WSMAN, "MaxEnvelopeSize"), "153600");
        let hdr = doc.find(0, NS_SOAP, "Header").unwrap();
        for (ns, local) in
            [(NS_WSMAN, "MaxEnvelopeSize"), (NS_WSMAN, "ResourceURI"), (NS_ADDRESSING, "Action")]
        {
            let i = doc.find(hdr, ns, local).unwrap();
            assert_eq!(doc.attr(i, "mustUnderstand"), Some("true"), "{local} mustUnderstand");
        }
        let locale = doc.find(hdr, NS_WSMAN, "Locale").unwrap();
        assert_eq!(doc.attr(locale, "lang"), Some("en-US"));
        assert_eq!(header_text(&doc, NS_ADDRESSING, "Address"), ANONYMOUS);
        let selector = doc.find(hdr, NS_WSMAN, "Selector");
        match shell_id {
            Some(id) => {
                let s = selector.expect("ShellId selector");
                assert_eq!(doc.attr(s, "Name"), Some("ShellId"));
                assert_eq!(doc.text(s), id);
            }
            None => assert!(selector.is_none()),
        }
        assert!(doc.find(0, NS_SOAP, "Body").is_some());
        doc
    }

    fn options_of(doc: &Doc) -> Vec<(String, String)> {
        doc.find_all(0, NS_WSMAN, "Option")
            .map(|i| (doc.attr(i, "Name").unwrap().to_string(), doc.text(i)))
            .collect()
    }

    fn body_text(doc: &Doc, local: &str) -> String {
        doc.text(doc.find(0, NS_SHELL, local).unwrap_or_else(|| panic!("missing {local}")))
    }

    fn opts(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn message_id_is_uuid() {
        let id = new_message_id();
        assert!(id.starts_with("uuid:"));
        assert!(uuid::Uuid::parse_str(&id[5..]).is_ok());
        assert_ne!(id, new_message_id());
    }

    #[test]
    fn create_shell_message() {
        let xml = create_shell(&header(), Some(r"C:\Users\a&b <x>"), 65001, Some(600));
        let doc = assert_common(&xml, ACTION_CREATE, None);
        assert_eq!(options_of(&doc), opts(&[("WINRS_NOPROFILE", "FALSE"), ("WINRS_CODEPAGE", "65001")]));
        assert_eq!(body_text(&doc, "InputStreams"), "stdin");
        assert_eq!(body_text(&doc, "OutputStreams"), "stdout stderr");
        assert_eq!(body_text(&doc, "WorkingDirectory"), r"C:\Users\a&b <x>");
        assert_eq!(body_text(&doc, "IdleTimeOut"), "PT600.000S");

        let bare = create_shell(&header(), None, 437, None);
        let doc = assert_common(&bare, ACTION_CREATE, None);
        assert!(doc.find(0, NS_SHELL, "WorkingDirectory").is_none());
        assert!(doc.find(0, NS_SHELL, "IdleTimeOut").is_none());
        assert_eq!(options_of(&doc)[1], ("WINRS_CODEPAGE".to_string(), "437".to_string()));
    }

    #[test]
    fn command_message() {
        let args = vec!["-NoProfile".to_string(), "-Command".to_string(), "\"a<b\" & 'c'\r\n".to_string()];
        let xml = command(&header(), SHELL_ID, "power&shell.exe", &args, true);
        let doc = assert_common(&xml, ACTION_COMMAND, Some(SHELL_ID));
        assert_eq!(
            options_of(&doc),
            opts(&[("WINRS_CONSOLEMODE_STDIN", "TRUE"), ("WINRS_SKIP_CMD_SHELL", "FALSE")])
        );
        assert_eq!(body_text(&doc, "Command"), "power&shell.exe");
        assert_eq!(body_text(&doc, "Arguments"), "-NoProfile -Command \"a<b\" & 'c'\r\n");

        let doc = assert_common(
            &command(&header(), SHELL_ID, "ipconfig", &[], true),
            ACTION_COMMAND,
            Some(SHELL_ID),
        );
        assert!(doc.find(0, NS_SHELL, "Arguments").is_none());
    }

    #[test]
    fn send_message() {
        let xml = send(&header(), SHELL_ID, COMMAND_ID, b"echo hi\r\n", true);
        let doc = assert_common(&xml, ACTION_SEND, Some(SHELL_ID));
        assert!(options_of(&doc).is_empty());
        let s = doc.find(0, NS_SHELL, "Stream").unwrap();
        assert_eq!(doc.attr(s, "Name"), Some("stdin"));
        assert_eq!(doc.attr(s, "CommandId"), Some(COMMAND_ID));
        assert_eq!(doc.attr(s, "End"), Some("true"));
        assert_eq!(BASE64.decode(doc.text(s)).unwrap(), b"echo hi\r\n");

        let doc = parse_back(&send(&header(), SHELL_ID, COMMAND_ID, b"", false));
        let s = doc.find(0, NS_SHELL, "Stream").unwrap();
        assert_eq!(doc.attr(s, "End"), None);
        assert_eq!(doc.text(s), "");
    }

    #[test]
    fn receive_message() {
        let xml = receive(&header(), SHELL_ID, COMMAND_ID);
        let doc = assert_common(&xml, ACTION_RECEIVE, Some(SHELL_ID));
        assert_eq!(options_of(&doc), opts(&[("WSMAN_CMDSHELL_OPTION_KEEPALIVE", "TRUE")]));
        let d = doc.find(0, NS_SHELL, "DesiredStream").unwrap();
        assert_eq!(doc.attr(d, "CommandId"), Some(COMMAND_ID));
        assert_eq!(doc.text(d), "stdout stderr");
    }

    #[test]
    fn signal_messages() {
        for (sig, code) in [(Signal::Terminate, SIGNAL_TERMINATE), (Signal::CtrlC, SIGNAL_CTRL_C)] {
            let xml = signal(&header(), SHELL_ID, COMMAND_ID, sig);
            let doc = assert_common(&xml, ACTION_SIGNAL, Some(SHELL_ID));
            let s = doc.find(0, NS_SHELL, "Signal").unwrap();
            assert_eq!(doc.attr(s, "CommandId"), Some(COMMAND_ID));
            assert_eq!(body_text(&doc, "Code"), code);
        }
    }

    #[test]
    fn delete_shell_message() {
        let xml = delete_shell(&header(), SHELL_ID);
        let doc = assert_common(&xml, ACTION_DELETE, Some(SHELL_ID));
        let body = doc.find(0, NS_SOAP, "Body").unwrap();
        assert_eq!(doc.subtree_end(body), body + 1, "body is empty");
    }

    #[test]
    fn hostile_header_values_stay_well_formed() {
        let h = Header {
            endpoint: "https://h/wsman?a=1&b=<2>\"'",
            message_id: "uuid:</a:MessageID>".to_string(),
            operation_timeout_secs: u64::MAX,
            max_envelope_size: u32::MAX,
            locale: "en\"US\u{1}\u{FFFF}",
        };
        let id = "x\"/><evil/>\u{0}";
        for xml in [
            create_shell(&h, Some("\u{7}]]>"), 0, Some(0)),
            command(&h, id, "\u{1b}[31m", &["\t\n".to_string()], false),
            send(&h, id, id, &[0, 255], true),
            receive(&h, id, id),
            signal(&h, id, id, Signal::CtrlC),
            delete_shell(&h, id),
        ] {
            let doc = parse_back(&xml);
            assert_eq!(header_text(&doc, NS_ADDRESSING, "To"), h.endpoint);
            assert_eq!(header_text(&doc, NS_ADDRESSING, "MessageID"), h.message_id);
        }
    }

    #[test]
    fn escape_round_trips_special_characters() {
        assert_eq!(escape("a&b<c>\"d'"), "a&amp;b&lt;c&gt;&quot;d&apos;");
        assert_eq!(escape("\r\n\t"), "&#13;&#10;&#9;");
        assert_eq!(escape("\u{0}\u{1F}\u{FFFE}ok é 😀"), "\u{FFFD}\u{FFFD}\u{FFFD}ok é 😀");
    }

    const CREATE_RESPONSE: &str = r#"<s:Envelope xml:lang="en-US" xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:x="http://schemas.xmlsoap.org/ws/2004/09/transfer" xmlns:w="http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd" xmlns:rsp="http://schemas.microsoft.com/wbem/wsman/1/windows/shell" xmlns:p="http://schemas.microsoft.com/wbem/wsman/1/wsman.xsd"><s:Header><a:Action>http://schemas.xmlsoap.org/ws/2004/09/transfer/CreateResponse</a:Action><a:MessageID>uuid:E7E3E0B6-1A2B-4C9E-8F1D-2F7B5A0C9D11</a:MessageID><a:To>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:To><a:RelatesTo>uuid:0AB58087-C2C3-0005-0000-000000010000</a:RelatesTo></s:Header><s:Body><x:ResourceCreated><a:Address>https://win.example:5986/wsman</a:Address><a:ReferenceParameters><w:ResourceURI>http://schemas.microsoft.com/wbem/wsman/1/windows/shell/cmd</w:ResourceURI><w:SelectorSet><w:Selector Name="ShellId">11C9A3C6-BE73-4B11-9D1B-7E4E1A9E0B2C</w:Selector></w:SelectorSet></a:ReferenceParameters></x:ResourceCreated><rsp:Shell xmlns:rsp="http://schemas.microsoft.com/wbem/wsman/1/windows/shell"><rsp:ShellId>11C9A3C6-BE73-4B11-9D1B-7E4E1A9E0B2C</rsp:ShellId><rsp:ResourceUri>http://schemas.microsoft.com/wbem/wsman/1/windows/shell/cmd</rsp:ResourceUri><rsp:Owner>WIN\admin</rsp:Owner><rsp:ClientIP>10.0.0.5</rsp:ClientIP><rsp:IdleTimeOut>PT7200.000S</rsp:IdleTimeOut><rsp:InputStreams>stdin</rsp:InputStreams><rsp:OutputStreams>stdout stderr</rsp:OutputStreams><rsp:ShellRunTime>P0DT0H0M0S</rsp:ShellRunTime><rsp:ShellInactivity>P0DT0H0M0S</rsp:ShellInactivity></rsp:Shell></s:Body></s:Envelope>"#;

    #[test]
    fn parses_shell_id() {
        assert_eq!(parse_shell_id(CREATE_RESPONSE).unwrap(), SHELL_ID);
        // Different prefixes, and only the selector (older servers omit rsp:Shell).
        let selector_only = r#"<?xml version="1.0"?>
<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope" xmlns:wsman="http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd" xmlns:t="http://schemas.xmlsoap.org/ws/2004/09/transfer">
  <env:Header/>
  <env:Body><t:ResourceCreated><wsman:SelectorSet>
    <wsman:Selector Name="Other">nope</wsman:Selector>
    <wsman:Selector Name="ShellId"> ABC-123 </wsman:Selector>
  </wsman:SelectorSet></t:ResourceCreated></env:Body>
</env:Envelope>"#;
        assert_eq!(parse_shell_id(selector_only).unwrap(), "ABC-123");
        // A ShellId in a foreign namespace does not count.
        let foreign = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:rsp="urn:other"><s:Body><rsp:ShellId>X</rsp:ShellId></s:Body></s:Envelope>"#;
        assert_eq!(parse_shell_id(foreign).unwrap_err().code, INVALID_RESPONSE);
    }

    const COMMAND_RESPONSE: &str = r#"<s:Envelope xml:lang="en-US" xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:w="http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd" xmlns:rsp="http://schemas.microsoft.com/wbem/wsman/1/windows/shell"><s:Header><a:Action>http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandResponse</a:Action><a:MessageID>uuid:9F0C2A11-77E4-4F55-A1C2-0D6E8B3F4A21</a:MessageID><a:To>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:To><a:RelatesTo>uuid:0AB58087-C2C3-0005-0000-000000010000</a:RelatesTo></s:Header><s:Body><rsp:CommandResponse><rsp:CommandId>6B0C9F2E-4B0B-4B6E-9A8E-3F1F2D8C7A10</rsp:CommandId></rsp:CommandResponse></s:Body></s:Envelope>"#;

    #[test]
    fn parses_command_id() {
        assert_eq!(parse_command_id(COMMAND_RESPONSE).unwrap(), COMMAND_ID);
        assert!(parse_command_id(CREATE_RESPONSE).is_err());
    }

    fn receive_response(body: &str) -> String {
        format!(
            r#"<s:Envelope xml:lang="en-US" xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:w="http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd" xmlns:rsp="http://schemas.microsoft.com/wbem/wsman/1/windows/shell"><s:Header><a:Action>http://schemas.microsoft.com/wbem/wsman/1/windows/shell/ReceiveResponse</a:Action><a:MessageID>uuid:3C1D5E77-2A40-4D7C-9E31-5B6A7C8D9E01</a:MessageID><a:To>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:To><a:RelatesTo>uuid:0AB58087-C2C3-0005-0000-000000010000</a:RelatesTo></s:Header><s:Body><rsp:ReceiveResponse>{body}</rsp:ReceiveResponse></s:Body></s:Envelope>"#
        )
    }

    fn stream(name: &str, data: &[u8], end: bool) -> String {
        let end = if end { r#" End="true""# } else { "" };
        format!(
            r#"<rsp:Stream Name="{name}" CommandId="{COMMAND_ID}"{end}>{}</rsp:Stream>"#,
            BASE64.encode(data)
        )
    }

    #[test]
    fn parses_running_receive_with_chunks() {
        let body = [
            stream("stdout", b"Windows IP Configuration\r\n", false),
            stream("stderr", b"warn 1\r\n", false),
            stream("stdout", b"\r\nEthernet adapter:\r\n", false),
            stream("stderr", b"warn 2", false),
            format!(r#"<rsp:CommandState CommandId="{COMMAND_ID}" State="http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandState/Running"></rsp:CommandState>"#),
        ]
        .concat();
        let got = parse_receive(&receive_response(&body)).unwrap();
        assert_eq!(got.stdout, b"Windows IP Configuration\r\n\r\nEthernet adapter:\r\n");
        assert_eq!(got.stderr, b"warn 1\r\nwarn 2");
        assert!(!got.done);
        assert_eq!(got.exit_code, None);
    }

    #[test]
    fn parses_done_receive_with_exit_code_and_empty_end_streams() {
        let body = [
            stream("stdout", b"last line\r\n", false),
            stream("stdout", b"", true),
            stream("stderr", b"", true),
            format!(r#"<rsp:CommandState CommandId="{COMMAND_ID}" State="http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandState/Done"><rsp:ExitCode>3</rsp:ExitCode></rsp:CommandState>"#),
        ]
        .concat();
        let got = parse_receive(&receive_response(&body)).unwrap();
        assert_eq!(
            got,
            Received { stdout: b"last line\r\n".to_vec(), stderr: vec![], done: true, exit_code: Some(3) }
        );

        // An all-empty final response, self-closing streams, DWORD exit code.
        let body = format!(
            r#"<rsp:Stream Name="stdout" CommandId="{COMMAND_ID}" End="true"/><rsp:Stream Name="stderr" CommandId="{COMMAND_ID}" End="true"/><rsp:CommandState CommandId="{COMMAND_ID}" State="http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandState/Done"><rsp:ExitCode>3221225786</rsp:ExitCode></rsp:CommandState>"#
        );
        let got = parse_receive(&receive_response(&body)).unwrap();
        assert!(got.done && got.stdout.is_empty() && got.stderr.is_empty());
        assert_eq!(got.exit_code, Some(0xC000_013Au32 as i32));
    }

    #[test]
    fn receive_rejects_bad_base64_and_exit_code() {
        let bad = receive_response(r#"<rsp:Stream Name="stdout" CommandId="x">!!!not base64</rsp:Stream>"#);
        assert_eq!(parse_receive(&bad).unwrap_err().code, INVALID_RESPONSE);
        let bad = receive_response(
            r#"<rsp:CommandState State=".../CommandState/Done"><rsp:ExitCode>99999999999</rsp:ExitCode></rsp:CommandState>"#,
        );
        assert!(parse_receive(&bad).is_err());
        // Unknown stream names and elements are ignored.
        let odd = receive_response(r#"<rsp:Stream Name="pr0n">AAAA</rsp:Stream><rsp:Extra a="b"/>"#);
        assert_eq!(parse_receive(&odd).unwrap(), Received::default());
    }

    const TIMEOUT_FAULT: &str = r#"<s:Envelope xml:lang="en-US" xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:x="http://schemas.xmlsoap.org/ws/2004/09/transfer" xmlns:e="http://schemas.xmlsoap.org/ws/2004/08/eventing" xmlns:n="http://schemas.xmlsoap.org/ws/2004/09/enumeration" xmlns:w="http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd" xmlns:p="http://schemas.microsoft.com/wbem/wsman/1/wsman.xsd"><s:Header><a:Action>http://schemas.dmtf.org/wbem/wsman/1/wsman/fault</a:Action><a:MessageID>uuid:5D7F3C2E-8A61-4E0B-B3A2-1C9D0E7F6A52</a:MessageID><a:To>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:To><a:RelatesTo>uuid:0AB58087-C2C3-0005-0000-000000010000</a:RelatesTo></s:Header><s:Body><s:Fault><s:Code><s:Value>s:Receiver</s:Value><s:Subcode><s:Value>w:TimedOut</s:Value></s:Subcode></s:Code><s:Reason><s:Text xml:lang="en-US">The WS-Management service cannot complete the operation within the time specified in OperationTimeout.  </s:Text></s:Reason><s:Detail><f:WSManFault xmlns:f="http://schemas.microsoft.com/wbem/wsman/1/wsmanfault" Code="2150858793" Machine="win.example"><f:Message>The WS-Management service cannot complete the operation within the time specified in OperationTimeout.  </f:Message></f:WSManFault></s:Detail></s:Fault></s:Body></s:Envelope>"#;

    const ACCESS_DENIED_FAULT: &str = r#"<s:Envelope xml:lang="en-US" xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:w="http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd"><s:Header><a:Action>http://schemas.dmtf.org/wbem/wsman/1/wsman/fault</a:Action><a:MessageID>uuid:1E2D3C4B-5A69-4788-9A0B-C1D2E3F40516</a:MessageID><a:To>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:To><a:RelatesTo>uuid:0AB58087-C2C3-0005-0000-000000010000</a:RelatesTo></s:Header><s:Body><s:Fault><s:Code><s:Value>s:Sender</s:Value><s:Subcode><s:Value>w:AccessDenied</s:Value></s:Subcode></s:Code><s:Reason><s:Text xml:lang="en-US">Access is denied. </s:Text></s:Reason><s:Detail><f:WSManFault xmlns:f="http://schemas.microsoft.com/wbem/wsman/1/wsmanfault" Code="5" Machine="win.example"><f:Message><f:ProviderFault provider="Shell cmd plugin" path="%systemroot%\system32\winrscmd.dll">Access is denied. </f:ProviderFault></f:Message></f:WSManFault></s:Detail></s:Fault></s:Body></s:Envelope>"#;

    #[test]
    fn operation_timeout_fault() {
        let fault = parse_receive(TIMEOUT_FAULT).unwrap_err();
        assert_eq!(fault.code, "w:TimedOut");
        assert_eq!(fault.wsman_code, Some(WSMAN_OPERATION_TIMEOUT));
        assert_eq!(
            fault.message,
            "The WS-Management service cannot complete the operation within the time specified in OperationTimeout."
        );
        assert!(fault.is_operation_timeout());
        assert!(check(TIMEOUT_FAULT).is_err());
        assert!(fault.to_string().contains("w:TimedOut (wsman 2150858793): The WS-Management"));
        // Either signal alone is enough.
        let by_code = Fault {
            code: "s:Receiver".into(),
            wsman_code: Some(WSMAN_OPERATION_TIMEOUT),
            message: "".into(),
        };
        assert!(by_code.is_operation_timeout());
        let by_subcode = Fault { code: "TimedOut".into(), wsman_code: None, message: "".into() };
        assert!(by_subcode.is_operation_timeout());
    }

    #[test]
    fn access_denied_fault() {
        let fault = parse_shell_id(ACCESS_DENIED_FAULT).unwrap_err();
        assert_eq!(
            fault,
            Fault { code: "w:AccessDenied".into(), wsman_code: Some(5), message: "Access is denied.".into() }
        );
        assert!(!fault.is_operation_timeout());
        assert_eq!(fault.to_string(), "WinRM fault w:AccessDenied (wsman 5): Access is denied.");
    }

    #[test]
    fn fault_without_detail_uses_reason_and_code() {
        let xml = r#"<S:Envelope xmlns:S="http://www.w3.org/2003/05/soap-envelope"><S:Body><S:Fault><S:Code><S:Value>S:Sender</S:Value></S:Code><S:Reason><S:Text>Bad
            request</S:Text></S:Reason></S:Fault></S:Body></S:Envelope>"#;
        let fault = check(xml).unwrap_err();
        assert_eq!(fault, Fault { code: "S:Sender".into(), wsman_code: None, message: "Bad request".into() });
    }

    #[test]
    fn check_accepts_plain_responses() {
        assert!(check(CREATE_RESPONSE).is_ok());
        assert!(check(COMMAND_RESPONSE).is_ok());
        let delete = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing"><s:Header><a:Action>http://schemas.xmlsoap.org/ws/2004/09/transfer/DeleteResponse</a:Action></s:Header><s:Body></s:Body></s:Envelope>"#;
        assert!(check(delete).is_ok());
    }

    #[test]
    fn garbage_is_err_not_panic() {
        let deep = "<a>".repeat(100_000);
        let cases: Vec<String> = vec![
            String::new(),
            "   ".into(),
            "not xml at all".into(),
            "<".into(),
            "<s:Envelope".into(),
            "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\">".into(),
            "<x:Envelope/>".into(),
            "<Envelope/>".into(),
            "<a></b>".into(),
            "<a/><b/>".into(),
            "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\">&bogus;</s:Envelope>".into(),
            "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" a=\"1\" a=\"2\"/>".into(),
            "<?xml version=\"1.0\"?><!DOCTYPE x [<!ENTITY a \"aaaa\">]><x>&a;&a;</x>".into(),
            "\u{0}\u{FFFF}<<<>>>&&&".into(),
            "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\"><s:Body>&#0;</s:Body></s:Envelope>"
                .into(),
            deep.clone(),
            format!("<s:Envelope xmlns:s=\"{NS_SOAP}\">{deep}"),
            CREATE_RESPONSE[..CREATE_RESPONSE.len() / 2].to_string(),
        ];
        for case in &cases {
            assert!(check(case).is_err(), "check accepted {:?}", &case[..case.len().min(60)]);
            assert!(parse_shell_id(case).is_err());
            assert!(parse_command_id(case).is_err());
            assert!(parse_receive(case).is_err());
            let _ = clean_clixml(case);
            let _ = clean_clixml(&format!("#< CLIXML\r\n{case}"));
        }
        // Nesting is capped well below quick-xml's u16 level counter.
        let nest = |n: usize| {
            format!("<s:Envelope xmlns:s=\"{NS_SOAP}\">{}{}</s:Envelope>", "<a>".repeat(n), "</a>".repeat(n))
        };
        assert!(check(&nest(MAX_DEPTH - 1)).is_ok());
        assert_eq!(parse_receive(&nest(MAX_DEPTH - 1)).unwrap(), Received::default());
        assert!(check(&nest(MAX_DEPTH)).is_err());
        assert!(check(&nest(70_000)).is_err());
    }

    const CLIXML: &str = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\"><Obj S=\"progress\" RefId=\"0\"><TN RefId=\"0\"><T>System.Management.Automation.PSCustomObject</T><T>System.Object</T></TN><MS><I64 N=\"SourceId\">1</I64><PR N=\"Record\"><AV>Preparing modules for first use.</AV><AI>0</AI><Nil /><PI>-1</PI><PC>-1</PC><T>Completed</T><SR>-1</SR><SD> </SD></PR></MS></Obj><S S=\"Error\">Get-Item : Cannot find path 'C:\\nope' because it does not exist._x000D__x000A_</S><S S=\"Error\">At line:1 char:1_x000D__x000A_</S><S S=\"Error\">+ Get-Item C:\\nope &amp; &lt;x&gt; caf\u{e9} _xD83D__xDE00_ a_x005F_b_x000D__x000A_</S><S S=\"Error\">    + CategoryInfo          : ObjectNotFound: (C:\\nope:String) [Get-Item], ItemNotFoundException_x000D__x000A_</S><S S=\"Verbose\">ignored verbose</S></Objs>";

    #[test]
    fn cleans_clixml() {
        assert_eq!(
            clean_clixml(CLIXML),
            "Get-Item : Cannot find path 'C:\\nope' because it does not exist.\r\n\
             At line:1 char:1\r\n\
             + Get-Item C:\\nope & <x> caf\u{e9} \u{1F600} a_b\r\n    \
             + CategoryInfo          : ObjectNotFound: (C:\\nope:String) [Get-Item], ItemNotFoundException\r\n"
        );
    }

    #[test]
    fn clixml_edge_cases() {
        // Progress only: nothing to show.
        let progress = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\"><Obj S=\"progress\" RefId=\"0\"><MS><I64 N=\"SourceId\">1</I64></MS></Obj></Objs>";
        assert_eq!(clean_clixml(progress), "");
        // Two blobs concatenated across Receive calls.
        let two = "#< CLIXML\r\n<Objs xmlns=\"http://schemas.microsoft.com/powershell/2004/04\"><S S=\"Error\">one_x000A_</S></Objs>#< CLIXML\r\n<Objs xmlns=\"http://schemas.microsoft.com/powershell/2004/04\"><S S=\"Error\">two</S></Objs>";
        assert_eq!(clean_clixml(two), "one\ntwo");
        // Plain stderr and broken CLIXML come back unchanged.
        assert_eq!(clean_clixml("'foo' is not recognized\r\n"), "'foo' is not recognized\r\n");
        let broken = "#< CLIXML\r\n<Objs><S S=\"Error\">half";
        assert_eq!(clean_clixml(broken), broken);
        // Lone surrogate and malformed escapes.
        assert_eq!(decode_clixml_escapes("_xD83D_x_x12_ _xZZZZ_"), "\u{FFFD}x_x12_ _xZZZZ_");
        assert_eq!(decode_clixml_escapes("é_x0041_"), "éA");
    }

    #[test]
    fn mutated_fixtures_never_panic() {
        let fixtures = [CREATE_RESPONSE, COMMAND_RESPONSE, TIMEOUT_FAULT, ACCESS_DENIED_FAULT, CLIXML];
        let pieces =
            ["<", ">", "&", "\"", "/", "=", ":", "&#", ";", "_x", "rsp:", "\u{0}", "\u{FFFD}", "]]>"];
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..3000 {
            let base = fixtures[round % fixtures.len()];
            let mut text: Vec<char> = base.chars().collect();
            for _ in 0..1 + next() % 4 {
                let at = (next() as usize) % (text.len() + 1);
                match next() % 3 {
                    0 if at < text.len() => {
                        text.remove(at);
                    }
                    1 => text.splice(at..at, pieces[(next() as usize) % pieces.len()].chars()).for_each(drop),
                    _ => text.truncate(at),
                }
            }
            let text: String = text.into_iter().collect();
            let _ = check(&text);
            let _ = parse_shell_id(&text);
            let _ = parse_command_id(&text);
            let _ = parse_receive(&text);
            let _ = clean_clixml(&text);
        }
    }
}
