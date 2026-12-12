//! # Blank's server, request, and response implementation
//!
//! This module contains the concrete implementation behind Blank's HTTP server API.
//! It is responsible for four connected jobs: storing server configuration and route
//! registrations, accepting TCP connections, turning incoming HTTP bytes into a
//! [`BlankReq`], and turning a view's [`BlankRes`] into bytes that can be written back
//! to the client.
//!
//! ## Request-to-response lifecycle
//!
//! A request follows this path:
//!
//! 1. A [`Blank`] value owns the configured host, TCP port, and route registry.
//! 2. `serve_await` and `serve_async` use the legacy blocking listener. `serve_rt`
//!    binds a nonblocking listener on Blank's runtime and drives socket readiness with
//!    the Linux epoll backend.
//! 3. The blocking listener assigns accepted connections to bounded OS threads; the
//!    runtime listener dispatches them as executor tasks.
//! 4. The worker reads one HTTP request, enforcing the configured header, body, and
//!    time limits, then parses the request line, headers, URL query, and supported form
//!    fields.
//! 5. The parsed request is matched against the route registry. A matching
//!    [`BlankView`] receives an immutable request and a mutable response builder.
//! 6. The response builder is serialized with a content length, content type,
//!    connection policy, any additional response headers, and the body bytes.
//! 7. The worker writes the response and either continues with a pipelined request or
//!    closes the TCP connection.
//!
//! ## Concurrency model
//!
//! The legacy listener uses blocking `accept()` rather than repeatedly checking an
//! idle socket. The operating system can therefore put the listener thread to sleep
//! until a connection arrives. Accepted connections use bounded OS worker threads.
//! `serve_rt` instead uses the executor and reactor, dispatching requests as tasks and
//! enforcing the same active-connection limit. Synchronous handlers run on runtime
//! workers; keep them short and use async handlers with `spawn_blocking` for long
//! blocking work.
//!
//! ## Protocol and implementation boundaries
//!
//! The implementation reads request bodies using either `Content-Length` or
//! `Transfer-Encoding: chunked`; chunked bodies are decoded and subject to the same
//! maximum body size. Other transfer codings and requests combining both framing
//! mechanisms are rejected. HTTP/1.1 connections support bounded keep-alive and ordered
//! pipelining; HTTP/1.0 persistence requires explicit opt-in. The parser supports the
//! HTTP versions and methods listed in the constants module; a known method that is
//! not in the supported set is distinguished from an unknown method.
//!
//! ## Examples
//!
//! A minimal server can register a view and block in the listener loop:
//!
//! ```no_run
//! use blank_web::{Blank, BlankReq, BlankRes};
//!
//! fn home(_request: &BlankReq, response: &mut BlankRes) {
//!     response.text("Hello from Blank");
//! }
//!
//! let mut app = Blank::new();
//! app.route_func("/", home);
//! app.serve_await().expect("server failed");
//! ```
//!
//! A server can also run on a background operating-system thread and be stopped
//! through its handle:
//!
//! ```no_run
//! use blank_web::{Blank, BlankReq, BlankRes};
//!
//! fn health(_request: &BlankReq, response: &mut BlankRes) {
//!     response.ok().text("healthy");
//! }
//!
//! let mut app = Blank::new();
//! app.port(0).route_func("/health", health);
//! let server = app.serve_async().expect("could not start server");
//! println!("listening at {}", server.local_addr());
//! server.async_stop().expect("could not stop server");
//! ```
//!

#[cfg(not(target_os = "linux"))]
use crate::constants::ERROR_RUNTIME_UNSUPPORTED;
use crate::constants::{
    BODY_BAD_GATEWAY, BODY_BAD_REQUEST, BODY_CONTENT_TOO_LARGE, BODY_FORBIDDEN,
    BODY_GATEWAY_TIMEOUT, BODY_HTTP_VERSION_NOT_SUPPORTED, BODY_INTERNAL_SERVER_ERROR,
    BODY_METHOD_NOT_ALLOWED, BODY_NOT_FOUND, BODY_NOT_IMPLEMENTED, BODY_REQUEST_ERROR,
    BODY_REQUEST_HEADERS_TOO_LARGE, BODY_REQUEST_TIMEOUT, BODY_SERVICE_UNAVAILABLE,
    BODY_TOO_MANY_REQUESTS, BODY_TRANSFER_ENCODING_NOT_SUPPORTED, BODY_UNAUTHORIZED, BlankError,
    CLIENT_THREAD_NAME, CONTENT_TYPE_FORM_URLENCODED, CONTENT_TYPE_HTML, CONTENT_TYPE_JSON,
    CONTENT_TYPE_MULTIPART_FORM_DATA, CONTENT_TYPE_OCTET_STREAM, CONTENT_TYPE_TEXT,
    COOKIE_CLEAR_ATTRIBUTES, COOKIE_DEFAULT_ATTRIBUTES, DEFAULT_PORT, ERROR_ACCEPT_CONNECTION,
    ERROR_BIND_SERVER, ERROR_SERVER_THREAD_PANIC, ERROR_SPAWN_SERVER_THREAD, HTTP_BAD_GATEWAY,
    HTTP_BAD_REQUEST, HTTP_BUFFER, HTTP_CONNECTION_CLOSE, HTTP_CONTENT_DISPOSITION_HEADER,
    HTTP_CONTENT_LENGTH_HEADER, HTTP_CONTENT_TYPE_HEADER, HTTP_CREATED, HTTP_FORBIDDEN, HTTP_FOUND,
    HTTP_GATEWAY_TIMEOUT, HTTP_HEADER_END, HTTP_HEADER_FIELDS_TOO_LARGE,
    HTTP_INTERNAL_SERVER_ERROR, HTTP_LINE_END, HTTP_METHOD_DELETE, HTTP_METHOD_GET,
    HTTP_METHOD_HEAD, HTTP_METHOD_NOT_ALLOWED, HTTP_METHOD_OPTIONS, HTTP_METHOD_PATCH,
    HTTP_METHOD_POST, HTTP_METHOD_PUT, HTTP_MOVED_PERMANENTLY, HTTP_NO_CONTENT, HTTP_NOT_FOUND,
    HTTP_NOT_IMPLEMENTED, HTTP_NOT_MODIFIED, HTTP_OK, HTTP_PARTIAL_CONTENT, HTTP_PAYLOAD_TOO_LARGE,
    HTTP_RANGE_NOT_SATISFIABLE, HTTP_REQUEST_TIMEOUT, HTTP_REQUEST_TIMEOUT_MS,
    HTTP_RESPONSE_CONNECTION, HTTP_RESPONSE_CONTENT_LENGTH, HTTP_RESPONSE_CONTENT_TYPE,
    HTTP_RESPONSE_LOCATION, HTTP_RESPONSE_SET_COOKIE, HTTP_RESPONSE_VERSION,
    HTTP_SERVICE_UNAVAILABLE, HTTP_TOO_MANY_REQUESTS, HTTP_TRANSFER_ENCODING_HEADER,
    HTTP_UNAUTHORIZED, HTTP_VERSION_NOT_SUPPORTED, HTTP_WRITE_TIMEOUT_MS, LOCALHOST,
    MAX_ACTIVE_CONNECTIONS, MAX_FORM_FIELD_SIZE, MAX_FORM_FIELDS, MAX_HTTP_BODY_SIZE,
    MAX_HTTP_HEADER_SIZE, MULTIPART_BOUNDARY_PARAMETER, MULTIPART_BOUNDARY_PREFIX,
    MULTIPART_FILENAME_PARAMETER, MULTIPART_FINAL_MARKER, MULTIPART_NAME_PARAMETER,
    REAL_HTTP_METHODS, SERVER_THREAD_NAME, SERVER_WAKE_TIMEOUT_MS, SUPPORTED_HTTP_METHODS,
    SUPPORTED_HTTP_VERSIONS,
};
use crate::router::{RouteMatch, Router, async_handler};
#[cfg(target_os = "linux")]
use crate::runtime::executor::{Executor, TimeoutError, TimerHandle};
#[cfg(target_os = "linux")]
use crate::runtime::net::TcpStream as RuntimeTcpStream;

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::ops::{Deref, Range};
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::UNIX_EPOCH;
use std::time::{Duration, Instant};

type SharedState = Arc<dyn Any + Send + Sync + 'static>;

const HTTP_KEEP_ALIVE_IDLE_TIMEOUT_MS: u64 = 15_000;
const HTTP_MAX_REQUESTS_PER_CONNECTION: usize = 100;

#[cfg(target_os = "linux")]
struct ActiveConnection(Arc<AtomicUsize>);

#[cfg(target_os = "linux")]
impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
type BeforeHook = Arc<dyn Fn(&BlankReq, &mut BlankRes) -> bool + Send + Sync + 'static>;
type AfterHook = Arc<dyn Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static>;

#[derive(Clone, Default)]
struct RequestState(Option<SharedState>);

#[derive(Clone, Default)]
struct MiddlewareConfig {
    before: Vec<BeforeHook>,
    after: Vec<AfterHook>,
    groups: Vec<GroupMiddleware>,
}

#[derive(Clone)]
struct GroupMiddleware {
    prefix: String,
    before: Vec<BeforeHook>,
    after: Vec<AfterHook>,
}

impl fmt::Debug for RequestState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("RequestState")
            .field(&self.0.is_some())
            .finish()
    }
}

impl PartialEq for RequestState {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }
}

impl Eq for RequestState {}

impl MiddlewareConfig {
    fn groups_for_path(&self, path: &str) -> Vec<&GroupMiddleware> {
        let mut groups = self
            .groups
            .iter()
            .filter(|group| route_group_matches(&group.prefix, path))
            .collect::<Vec<_>>();
        groups.sort_by_key(|group| route_segment_count(&group.prefix));
        groups
    }
}

/// A TCP port number used by a Blank server.
///
/// `Port` is an alias for `u16`, so it has the same representation and accepts the
/// same values as Rust's unsigned 16-bit integer. It exists to make APIs and fields
/// that specifically represent network ports easier to identify when reading the
/// code. It does not add validation or reserve a port by itself; the operating system
/// checks whether the requested address can be bound when the server starts.
///
/// Port `0` asks the operating system to choose an available local port. With
/// [`Blank::serve_async`], the selected address can be retrieved from
/// [`BlankServer::local_addr`].
///
/// # Examples
///
/// ```text
/// use blank_web::{Blank, Port};
///
/// let mut app = Blank::new();
/// let port: Port = 7600;
/// app.port(port);
/// assert_eq!(app.get_port(), 7600);
/// ```
///
/// ```no_run
/// use blank_web::Blank;
///
/// let mut app = Blank::new();
/// app.port(0);
/// let server = app.serve_async().expect("bind failed");
/// println!("operating system selected {}", server.local_addr().port());
/// server.async_stop().expect("stop failed");
/// ```
pub type Port = u16;

/// The host or IP-address string to which a Blank listener binds.
///
/// `Host` is an alias for [`String`]; it is not a DNS lookup result, socket address,
/// or validated hostname type. The value is combined with a [`Port`] when the listener
/// is created. The default is the `LOCALHOST` constant. A caller can replace it with
/// another bindable address before starting the server. Whether an address is
/// available and valid for the current machine is ultimately determined by
/// [`TcpListener::bind`].
///
/// # Examples
///
/// ```text
/// use blank_web::{Blank, Host};
///
/// let host: Host = "127.0.0.1".to_string();
/// let mut app = Blank::new();
/// app.host(host);
/// assert_eq!(app.get_host(), "127.0.0.1");
/// ```
///
/// ```
/// use blank_web::Blank;
///
/// let mut app = Blank::new();
/// app.host("localhost").port(7600);
/// assert_eq!(app.get_host(), "localhost");
/// assert_eq!(app.get_port(), 7600);
/// ```
pub type Host = String;

/// The map representation used for parsed request headers and stored response headers.
///
/// Each map key is a header name normalized to lowercase. Each value is a `Vec<String>`
/// rather than a single string because HTTP messages can contain repeated fields with
/// the same name. The order in which values are appended is retained within that
/// vector. This type alias does not itself perform normalization or validation; those
/// rules are applied by the request parser and the `BlankRes` header methods.
///
/// # Examples
///
/// ```
/// use blank_web::BlankHeaders;
///
/// let mut headers = BlankHeaders::new();
/// headers.entry("accept".to_string()).or_default().push("text/html".into());
/// headers.entry("accept".to_string()).or_default().push("application/json".into());
/// assert_eq!(headers["accept"].len(), 2);
/// ```
///
/// ```
/// use blank_web::BlankHeaders;
///
/// let mut headers = BlankHeaders::new();
/// headers.insert("content-type".into(), vec!["application/json".into()]);
/// assert_eq!(headers.get("content-type").unwrap()[0], "application/json");
/// ```
pub type BlankHeaders = HashMap<String, Vec<String>>;

/// The map representation used for parsed URL query parameters.
///
/// A query key maps to all decoded values supplied for that key. Repeated parameters
/// are not collapsed: a request target such as `/search?tag=rust&tag=web` produces one
/// `tag` entry with two values. Values are URL-decoded before being stored, including
/// conversion of `+` to a space and decoding of valid percent-encoded bytes. The map
/// uses the decoded parameter name as its key.
///
/// # Examples
///
/// ```text
/// use blank_web::BlankQuery;
///
/// let mut query = BlankQuery::new();
/// query.entry("tag".into()).or_default().push("rust".into());
/// query.entry("tag".into()).or_default().push("web".into());
/// assert_eq!(query["tag"], vec!["rust", "web"]);
/// ```
///
/// ```text
/// use blank_web::BlankQuery;
///
/// let mut query = BlankQuery::new();
/// query.insert("page".into(), vec!["2".into()]);
/// assert_eq!(query.get("page").unwrap().first().map(String::as_str), Some("2"));
/// ```
pub type BlankQuery = HashMap<String, Vec<String>>;

/// The map representation used for parsed HTML form fields.
///
/// Form field names map to vectors so that repeated names can be represented without
/// discarding values. URL-encoded forms and text parts from multipart forms populate
/// this map. Multipart file parts are intentionally skipped by the current parser, so
/// their file contents do not appear in `BlankForms`. The parser also applies limits to
/// the number of distinct fields and the byte length of each field value.
///
/// # Examples
///
/// ```text
/// use blank_web::BlankForms;
///
/// let mut forms = BlankForms::new();
/// forms.entry("color".into()).or_default().push("blue".into());
/// forms.entry("color".into()).or_default().push("green".into());
/// assert_eq!(forms["color"].len(), 2);
/// ```
///
/// ```text
/// use blank_web::BlankForms;
///
/// let mut forms = BlankForms::new();
/// forms.insert("username".into(), vec!["kyam".into()]);
/// assert_eq!(forms["username"][0], "kyam");
/// ```
pub type BlankForms = HashMap<String, Vec<String>>;

#[derive(Clone, Debug)]
enum RequestText {
    Owned(String),
    Backed(Range<usize>),
}

impl Default for RequestText {
    fn default() -> Self {
        Self::Owned(String::new())
    }
}

impl RequestText {
    fn as_str<'a>(&'a self, backing: Option<&'a Arc<Vec<u8>>>) -> &'a str {
        match self {
            Self::Owned(value) => value,
            Self::Backed(range) => {
                let bytes = &backing.expect("borrowed request text has a backing buffer")[..];
                std::str::from_utf8(&bytes[range.clone()])
                    .expect("parsed request text is valid UTF-8")
            }
        }
    }
}

#[derive(Clone, Debug)]
enum RequestBytes {
    Owned(Vec<u8>),
    Backed(Range<usize>),
}

impl Default for RequestBytes {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl RequestBytes {
    fn as_slice<'a>(&'a self, backing: Option<&'a Arc<Vec<u8>>>) -> &'a [u8] {
        match self {
            Self::Owned(value) => value,
            Self::Backed(range) => {
                &backing.expect("borrowed request body has a backing buffer")[range.clone()]
            }
        }
    }
}

#[derive(Clone, Debug)]
struct HeaderRange {
    name: Range<usize>,
    value: Range<usize>,
}

#[derive(Clone, Debug)]
enum HeaderSource {
    Owned(BlankHeaders),
    Backed(Vec<HeaderRange>),
}

#[derive(Debug)]
struct RequestHeaders {
    source: HeaderSource,
    cached: OnceLock<BlankHeaders>,
}

impl Default for RequestHeaders {
    fn default() -> Self {
        Self {
            source: HeaderSource::Owned(BlankHeaders::new()),
            cached: OnceLock::new(),
        }
    }
}

impl Clone for RequestHeaders {
    fn clone(&self) -> Self {
        let cached = OnceLock::new();
        if let Some(headers) = self.cached.get() {
            let _ = cached.set(headers.clone());
        }
        Self {
            source: self.source.clone(),
            cached,
        }
    }
}

impl RequestHeaders {
    fn backed(headers: Vec<HeaderRange>) -> Self {
        Self {
            source: HeaderSource::Backed(headers),
            cached: OnceLock::new(),
        }
    }

    fn as_map<'a>(&'a self, backing: Option<&'a Arc<Vec<u8>>>) -> &'a BlankHeaders {
        self.cached.get_or_init(|| match &self.source {
            HeaderSource::Owned(headers) => headers.clone(),
            HeaderSource::Backed(headers) => {
                let bytes = &backing.expect("borrowed headers have a backing buffer")[..];
                let mut values = BlankHeaders::new();
                for header in headers {
                    let name = std::str::from_utf8(&bytes[header.name.clone()])
                        .expect("parsed header names are valid UTF-8")
                        .to_ascii_lowercase();
                    let value = std::str::from_utf8(&bytes[header.value.clone()])
                        .expect("parsed header values are valid UTF-8")
                        .to_string();
                    values.entry(name).or_default().push(value);
                }
                values
            }
        })
    }

    fn first_value<'a>(&'a self, backing: Option<&'a Arc<Vec<u8>>>, name: &str) -> Option<&'a str> {
        match &self.source {
            HeaderSource::Owned(headers) => headers
                .get(&name.to_ascii_lowercase())
                .and_then(|values| values.first())
                .map(String::as_str),
            HeaderSource::Backed(headers) => {
                let bytes = &backing.expect("borrowed headers have a backing buffer")[..];
                headers
                    .iter()
                    .find(|header| bytes[header.name.clone()].eq_ignore_ascii_case(name.as_bytes()))
                    .map(|header| {
                        std::str::from_utf8(&bytes[header.value.clone()])
                            .expect("parsed header values are valid UTF-8")
                    })
            }
        }
    }

    fn has_token(&self, backing: Option<&Arc<Vec<u8>>>, name: &str, expected: &str) -> bool {
        match &self.source {
            HeaderSource::Owned(headers) => headers
                .get(&name.to_ascii_lowercase())
                .into_iter()
                .flatten()
                .flat_map(|value| value.split(','))
                .any(|value| value.trim().eq_ignore_ascii_case(expected)),
            HeaderSource::Backed(headers) => {
                let bytes = &backing.expect("borrowed headers have a backing buffer")[..];
                headers
                    .iter()
                    .filter(|header| {
                        bytes[header.name.clone()].eq_ignore_ascii_case(name.as_bytes())
                    })
                    .any(|header| {
                        std::str::from_utf8(&bytes[header.value.clone()])
                            .expect("parsed header values are valid UTF-8")
                            .split(',')
                            .any(|value| value.trim().eq_ignore_ascii_case(expected))
                    })
            }
        }
    }
}

/// The parsed HTTP request passed to a registered [`BlankView`].
///
/// A `BlankReq` is created by the HTTP parser for a single accepted connection. The
/// request is then borrowed immutably by the view function; views inspect it through
/// accessors instead of changing the parsed request. Its fields are private so that
/// callers cannot accidentally make the stored route disagree with the parsed target,
/// or change the relationship between raw bytes and decoded query/form data.
///
/// The request keeps both the original body bytes and the parsed representations that
/// are useful for common web handlers:
///
/// - `method`, `route`, and `version` describe the request line;
/// - `headers` stores normalized header names and all values for repeated headers;
/// - `body` stores the decoded request payload as bytes;
/// - `query` stores decoded URL query parameters;
/// - `forms` stores supported URL-encoded and multipart text fields.
///
/// Header lookup is case-insensitive because names are normalized to lowercase during
/// parsing. Query and form field names are looked up using the decoded key as stored;
/// this implementation does not case-fold those names. Repeated values are available
/// through the `*_values` accessors, while singular accessors return the first value.
///
/// A query string is not part of `route()`. For example, `/items?id=7` is routed using
/// `/items`, while `id=7` is available through `query_value("id")`. The raw body is
/// independent of the form parser: callers can always inspect bytes with `body()` and
/// can request UTF-8 interpretation with `body_text()`.
///
/// # Examples
///
/// The request is normally received as the first argument of a view:
///
/// ```
/// use blank_web::{BlankReq, BlankRes};
///
/// fn inspect(request: &BlankReq, response: &mut BlankRes) {
///     let method = request.method();
///     let path = request.route();
///     response.text(format!("{method} {path}"));
/// }
/// ```
///
/// Query parameters and headers can be read without parsing the raw request again:
///
/// ```
/// use blank_web::{BlankReq, BlankRes};
///
/// fn search(request: &BlankReq, response: &mut BlankRes) {
///     let term = request.query_value("q").unwrap_or("");
///     let preferred = request.header("accept").unwrap_or("not supplied");
///     response.text(format!("q={term}; accept={preferred}"));
/// }
/// ```
///
/// For payloads that may not be UTF-8, use `body()` rather than assuming `body_text()`
/// will succeed. A UTF-8 conversion failure is reported as `std::str::Utf8Error` and
/// does not mutate or discard the original bytes.
#[derive(Clone, Default)]
pub struct BlankReq {
    /// The method token from the request line, stored as received after whitespace
    /// separation. Method support is checked by the parser before a request is passed
    /// to a view. Use [`BlankReq::method`] for read-only access and [`BlankReq::is_get`]
    /// or [`BlankReq::is_post`] for the convenience checks provided here.
    method: RequestText,

    /// The origin-form request path used for trie matching, without its query string.
    /// A request target `/users/4?expand=true` therefore stores `/users/4` here. The
    /// matched route's decoded captures are exposed separately through [`BlankReq::param`]
    /// and [`BlankReq::params`].
    route: RequestText,

    /// Decoded values captured by `:parameter` and `*catch-all` route segments.
    params: HashMap<String, String>,

    /// The HTTP version token from the request line. The parser validates this token
    /// against the supported-version list before constructing the request. It remains
    /// available for handlers that need to inspect which supported version the client
    /// used.
    version: RequestText,

    /// All parsed request headers. Names are normalized to lowercase and each name
    /// maps to a vector so that repeated header fields remain accessible. Prefer
    /// [`BlankReq::header`] for the first value or [`BlankReq::header_values`] when
    /// repeated values matter.
    headers: RequestHeaders,

    /// The request payload after transfer framing is removed, limited by the configured
    /// maximum body size. Length-framed bodies are represented as a byte range into the
    /// shared request buffer; chunked bodies are decoded into owned bytes. HTTP payloads
    /// remain bytes because they are not necessarily text. Use [`BlankReq::body_text`]
    /// only when UTF-8 is appropriate.
    body: RequestBytes,

    /// Reusable request bytes backing parsed line tokens, headers, and body.
    backing: Option<Arc<Vec<u8>>>,

    /// Decoded query parameters extracted from the request target. Repeated keys keep
    /// all values in insertion order. Query parsing errors prevent the request from
    /// reaching a view.
    query: BlankQuery,

    /// Parsed form fields for the content types recognized by the request parser.
    /// URL-encoded fields and multipart text fields are included; multipart file parts
    /// are skipped by the current implementation.
    forms: BlankForms,

    /// Shared typed state configured on the application serving this request.
    state: RequestState,
}

impl PartialEq for BlankReq {
    fn eq(&self, other: &Self) -> bool {
        self.method() == other.method()
            && self.route() == other.route()
            && self.params == other.params
            && self.version() == other.version()
            && self.headers() == other.headers()
            && self.body() == other.body()
            && self.query == other.query
            && self.forms == other.forms
            && self.state == other.state
    }
}

impl Eq for BlankReq {}

impl fmt::Debug for BlankReq {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BlankReq")
            .field("method", &self.method())
            .field("route", &self.route())
            .field("params", &self.params)
            .field("version", &self.version())
            .field("headers", &self.headers())
            .field("body", &self.body())
            .field("query", &self.query)
            .field("forms", &self.forms)
            .field("state", &self.state)
            .finish()
    }
}

/// Provides read-only map access to a request's headers.
///
/// Dereferencing `BlankReq` yields `&BlankHeaders`, not a mutable reference. This is a
/// convenience for code that wants to use ordinary map operations on the complete
/// header collection. The same lowercase-key convention and vector-of-values
/// representation used by [`BlankReq::headers`] apply.
///
/// # Examples
///
/// ```
/// use blank_web::BlankReq;
///
/// fn read_accept(request: &BlankReq) -> Option<&String> {
///     request.get("accept").and_then(|values| values.first())
/// }
/// ```
///
/// For most handlers, the named accessors are more direct:
///
/// ```
/// use blank_web::BlankReq;
///
/// fn read_host(request: &BlankReq) -> Option<&str> {
///     request.header("Host")
/// }
/// ```
impl Deref for BlankReq {
    type Target = BlankHeaders;

    /// Borrows the request's header map for standard map-style lookup.
    ///
    /// The returned reference is immutable and points to the same lowercase-keyed map
    /// exposed by [`BlankReq::headers`]. This implementation exists for convenience;
    /// it does not create a copy or provide mutable access to request headers.
    ///
    /// Examples: `request.get("accept")` performs an ordinary map lookup through
    /// deref coercion, while `request.header("Accept")` uses the dedicated
    /// case-insensitive accessor.
    fn deref(&self) -> &Self::Target {
        self.headers.as_map(self.backing.as_ref())
    }
}

impl BlankReq {
    /// Returns the HTTP method token for this request.
    ///
    /// The returned string is borrowed from the request and remains valid for as long
    /// as the request is borrowed. The parser checks method support before a view is
    /// invoked, but this accessor reports the method string rather than converting it
    /// to an enum. Use this when a handler needs to display, log, or branch on the
    /// original method token.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn endpoint(request: &BlankReq, response: &mut BlankRes) {
    ///     response.text(format!("method: {}", request.method()));
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn is_read(request: &BlankReq) -> bool {
    ///     request.method() == "GET"
    /// }
    /// ```
    pub fn method(&self) -> &str {
        self.method.as_str(self.backing.as_ref())
    }

    /// Returns the path used to select the registered view, excluding the query string.
    ///
    /// The returned path is the request path, not the registered route pattern. It
    /// excludes the query string; use [`BlankReq::query`] or [`BlankReq::query_value`]
    /// to inspect query parameters.
    ///
    /// # Examples
    ///
    /// For `/products/8?currency=INR`, this method returns `/products/8`.
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn product(request: &BlankReq, response: &mut BlankRes) {
    ///     response.text(request.route());
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn is_root(request: &BlankReq) -> bool {
    ///     request.route() == "/"
    /// }
    /// ```
    pub fn route(&self) -> &str {
        self.route.as_str(self.backing.as_ref())
    }

    /// Returns the decoded value captured for one named path parameter.
    ///
    /// Parameters are populated after a route matches. Values captured by `:name`
    /// contain one decoded path segment; values captured by `*name` contain the
    /// remaining decoded path, including any intervening slashes. A plus sign remains
    /// a plus sign in path values.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn user(request: &BlankReq, response: &mut BlankRes) {
    ///     response.text(request.param("id").unwrap_or("missing"));
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// let request = BlankReq::default();
    /// assert_eq!(request.param("id"), None);
    /// ```
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params.get(name).map(String::as_str)
    }

    /// Returns all decoded path parameters captured for the matched route.
    ///
    /// The map is empty before a route is matched and for routes without parameters.
    /// Parameter names are those used in the registered `:name` or `*name` segments.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn show_parameters(request: &BlankReq, response: &mut BlankRes) {
    ///     response.text(format!("{:?}", request.params()));
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// assert!(BlankReq::default().params().is_empty());
    /// ```
    pub fn params(&self) -> &HashMap<String, String> {
        &self.params
    }

    /// Returns the application state as the requested type, when configured.
    ///
    /// The state is shared by reference across request handlers. The requested type
    /// must be the same concrete type passed to [`Blank::state`].
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// let request = BlankReq::default();
    /// assert!(request.state::<String>().is_none());
    /// ```
    pub fn state<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.state.0.as_deref()?.downcast_ref::<T>()
    }

    /// Returns the HTTP version token accepted by the request parser.
    ///
    /// The parser rejects versions outside the supported list before it creates a
    /// `BlankReq`. This method is useful for diagnostics or protocol-sensitive handler
    /// logic; most application views do not need to branch on it.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn show_version(request: &BlankReq, response: &mut BlankRes) {
    ///     response.text(request.version());
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn is_http_11(request: &BlankReq) -> bool {
    ///     request.version() == "HTTP/1.1"
    /// }
    /// ```
    pub fn version(&self) -> &str {
        self.version.as_str(self.backing.as_ref())
    }

    /// Returns the complete parsed header map.
    ///
    /// Header names are stored in lowercase, and a name maps to a vector of values.
    /// This method exposes the map immutably; callers can inspect or iterate over it but
    /// cannot alter the request. It is useful when a handler needs to inspect headers
    /// that do not have a dedicated accessor.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn header_count(request: &BlankReq) -> usize {
    ///     request.headers().len()
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn all_header_names(request: &BlankReq) -> Vec<&str> {
    ///     request.headers().keys().map(String::as_str).collect()
    /// }
    /// ```
    pub fn headers(&self) -> &BlankHeaders {
        self.headers.as_map(self.backing.as_ref())
    }

    /// Returns the first value associated with a request header name.
    ///
    /// `name` is converted to ASCII lowercase before the map lookup, so `Host`, `HOST`,
    /// and `host` refer to the same stored key. When the request contains repeated
    /// values for a header, this method returns only the first one. It returns `None`
    /// when that header was not present. The returned value is borrowed and is not
    /// copied or modified.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn content_type(request: &BlankReq, response: &mut BlankRes) {
    ///     response.text(request.header("Content-Type").unwrap_or("missing"));
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn has_json_body(request: &BlankReq) -> bool {
    ///     request.header("content-type").unwrap_or("").starts_with("application/json")
    /// }
    /// ```
    ///
    /// Use [`BlankReq::header_values`] when every repeated value is significant.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.first_value(self.backing.as_ref(), name)
    }

    /// Returns all values associated with a request header name.
    ///
    /// The name lookup is case-insensitive because the supplied name is normalized to
    /// lowercase. `Some` contains a borrowed slice of every value stored for that
    /// header; `None` means the header is absent. A present header has at least one
    /// value, because values are inserted as they are parsed.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn accepted_types(request: &BlankReq) -> &[String] {
    ///     request.header_values("Accept").unwrap_or(&[])
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn has_multiple_cookie_fields(request: &BlankReq) -> bool {
    ///     request.header_values("cookie").map_or(false, |values| values.len() > 1)
    /// }
    /// ```
    pub fn header_values(&self, name: &str) -> Option<&[String]> {
        self.headers
            .as_map(self.backing.as_ref())
            .get(&name.to_ascii_lowercase())
            .map(Vec::as_slice)
    }

    /// Returns the complete request body as a borrowed byte slice.
    ///
    /// The bytes are retained independently of the parsed query and form maps. No
    /// character encoding conversion is performed, so this is the appropriate accessor
    /// for arbitrary binary payloads or for parsers that need the original bytes. The
    /// returned slice is empty when the request has nobody.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn payload_size(request: &BlankReq, response: &mut BlankRes) {
    ///     response.text(request.body().len().to_string());
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn has_payload(request: &BlankReq) -> bool {
    ///     !request.body().is_empty()
    /// }
    /// ```
    pub fn body(&self) -> &[u8] {
        self.body.as_slice(self.backing.as_ref())
    }

    /// Interprets the request body as UTF-8 and returns it as text.
    ///
    /// This does not allocate a new `String`; on success it returns a string slice that
    /// borrows the original body. It can fail when any body byte sequence is not valid
    /// UTF-8. Callers should handle that error rather than assuming all HTTP request
    /// bodies are textual. For opaque or binary data, use [`BlankReq::body`] instead.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn echo_text(request: &BlankReq, response: &mut BlankRes) {
    ///     match request.body_text() {
    ///         Ok(text) => { response.text(text); }
    ///         Err(_) => { response.bad_request(); }
    ///     }
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn text_length(request: &BlankReq) -> Result<usize, std::str::Utf8Error> {
    ///     Ok(request.body_text()?.len())
    /// }
    /// ```
    pub fn body_text(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(self.body())
    }

    /// Returns the first `Content-Type` request header, if one was supplied.
    ///
    /// The lookup uses the same case-insensitive header handling as
    /// [`BlankReq::header`]. The returned value is the header value as parsed, including
    /// any parameters such as a multipart boundary or a charset declaration. This
    /// accessor reports the declared type; it does not infer a type from the body bytes.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn describe_body(request: &BlankReq, response: &mut BlankRes) {
    ///     response.text(request.content_type().unwrap_or("no content type"));
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn is_form(request: &BlankReq) -> bool {
    ///     request.content_type().unwrap_or("").starts_with("application/x-www-form-urlencoded")
    /// }
    /// ```
    pub fn content_type(&self) -> Option<&str> {
        self.header(HTTP_CONTENT_TYPE_HEADER)
    }

    /// Returns the complete parsed query-parameter map.
    ///
    /// The map contains decoded names and values. Multiple occurrences of the same
    /// parameter name are retained in a vector instead of being overwritten. A request
    /// without a query string has an empty map. This accessor exposes the collection
    /// immutably; use [`BlankReq::query_value`] for the common first-value lookup.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn query_key_count(request: &BlankReq) -> usize {
    ///     request.query().len()
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn has_filter(request: &BlankReq) -> bool {
    ///     request.query().contains_key("filter")
    /// }
    /// ```
    pub fn query(&self) -> &BlankQuery {
        &self.query
    }

    /// Returns the first decoded value for a query parameter.
    ///
    /// Parameter names are matched exactly after URL decoding; unlike header names,
    /// query names are not case-insensitive. If a key occurs more than once, only its
    /// first stored value is returned. The result is `None` when the parameter is not
    /// present. Use [`BlankReq::query_values`] to retrieve the entire repeated-value
    /// slice.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn greeting(request: &BlankReq, response: &mut BlankRes) {
    ///     let name = request.query_value("name").unwrap_or("visitor");
    ///     response.text(format!("Hello, {name}"));
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn page_number(request: &BlankReq) -> usize {
    ///     request.query_value("page").and_then(|value| value.parse().ok()).unwrap_or(1)
    /// }
    /// ```
    pub fn query_value(&self, name: &str) -> Option<&str> {
        self.query
            .get(name)
            .and_then(|values| values.first())
            .map(String::as_str)
    }

    /// Returns every decoded value for one query parameter name.
    ///
    /// This method is useful for repeated query parameters such as
    /// `?tag=rust&tag=networking`. It returns a borrowed slice containing all values, or
    /// `None` if the parameter name does not occur. The values are already URL-decoded
    /// by the request parser.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn tags(request: &BlankReq) -> &[String] {
    ///     request.query_values("tag").unwrap_or(&[])
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn has_tag(request: &BlankReq, wanted: &str) -> bool {
    ///     request.query_values("tag").is_some_and(|values| values.iter().any(|v| v == wanted))
    /// }
    /// ```
    pub fn query_values(&self, name: &str) -> Option<&[String]> {
        self.query.get(name).map(Vec::as_slice)
    }

    /// Returns the complete map of parsed form fields.
    ///
    /// The parser populates this map only for the supported form media types:
    /// `application/x-www-form-urlencoded` and `multipart/form-data`. Multipart text
    /// fields are included, while multipart file parts are skipped. Repeated field names
    /// retain their values in a vector. Other content types leave this map empty, even
    /// though the raw request body remains available through [`BlankReq::body`].
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn field_count(request: &BlankReq) -> usize {
    ///     request.forms().len()
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn contains_email(request: &BlankReq) -> bool {
    ///     request.forms().contains_key("email")
    /// }
    /// ```
    pub fn forms(&self) -> &BlankForms {
        &self.forms
    }

    /// Returns the first parsed value for a form field name.
    ///
    /// Field names are compared exactly; the lookup is not case-insensitive. If the
    /// same field appears multiple times, this method returns its first value. It
    /// returns `None` when the field is absent. Use [`BlankReq::form_values`] when a
    /// repeated field is expected, such as a group of checkboxes with the same name.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn submit(request: &BlankReq, response: &mut BlankRes) {
    ///     let username = request.form("username").unwrap_or("anonymous");
    ///     response.text(format!("received {username}"));
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn remember_me(request: &BlankReq) -> bool {
    ///     request.form("remember").is_some_and(|value| value == "yes")
    /// }
    /// ```
    pub fn form(&self, name: &str) -> Option<&str> {
        self.forms
            .get(name)
            .and_then(|values| values.first())
            .map(String::as_str)
    }

    /// Returns all parsed values associated with one form field name.
    ///
    /// The returned slice preserves the order in which matching fields were parsed.
    /// A missing field produces `None`; a present field produces `Some` with one or
    /// more values. This is the appropriate accessor for repeated form controls that
    /// share a name.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn selected_options(request: &BlankReq) -> &[String] {
    ///     request.form_values("option").unwrap_or(&[])
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn chose_anything(request: &BlankReq) -> bool {
    ///     request.form_values("option").is_some_and(|values| !values.is_empty())
    /// }
    /// ```
    pub fn form_values(&self, name: &str) -> Option<&[String]> {
        self.forms.get(name).map(Vec::as_slice)
    }

    /// Reports whether the parsed method token is exactly `POST`.
    ///
    /// This is a convenience comparison against the POST method constant. It does not
    /// change method support and does not make a POST request routable by itself; the
    /// parser still applies the configured supported-method list before calling a view.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn post_only_logic(request: &BlankReq, response: &mut BlankRes) {
    ///     if request.is_post() { response.text("POST"); }
    ///     else { response.method_not_allowed(); }
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn is_not_a_post(request: &BlankReq) -> bool {
    ///     !request.is_post()
    /// }
    /// ```
    pub fn is_post(&self) -> bool {
        self.method() == HTTP_METHOD_POST
    }

    /// Reports whether the parsed method token is exactly `GET`.
    ///
    /// This method is a convenience comparison; it does not inspect the request body or
    /// route and does not perform any additional validation. A request reaches a view
    /// only after the parser has accepted its method according to the supported-method
    /// constants.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{BlankReq, BlankRes};
    /// fn read_endpoint(request: &BlankReq, response: &mut BlankRes) {
    ///     if request.is_get() { response.text("read request"); }
    ///     else { response.method_not_allowed(); }
    /// }
    /// ```
    ///
    /// ```
    /// use blank_web::BlankReq;
    /// fn should_read(request: &BlankReq) -> bool {
    ///     request.is_get() && request.query_value("id").is_some()
    /// }
    /// ```
    pub fn is_get(&self) -> bool {
        self.method() == HTTP_METHOD_GET
    }
}

/// Compatibility function-pointer type accepted by Blank's route builders.
///
/// A view receives a shared reference to the parsed request and a mutable reference to
/// a response builder. The request can be inspected but not modified; the response is
/// the place where the handler chooses a status, body, content type, headers, cookies,
/// or redirect. Route builders accept this function-pointer type as well as capturing
/// closures. Handlers are stored as shared, thread-safe callables.
///
/// The view does not write to the TCP stream. After the function returns, Blank
/// serializes the response and writes it on the connection worker.
///
/// # Examples
///
/// ```
/// use blank_web::{Blank, BlankReq, BlankRes, BlankView};
///
/// fn home(_request: &BlankReq, response: &mut BlankRes) {
///     response.html("<h1>Home</h1>");
/// }
///
/// let view: BlankView = home;
/// let mut app = Blank::new();
/// app.route_func("/", view);
/// ```
///
/// ```
/// use blank_web::{Blank, BlankRes};
/// let greeting = String::from("hello");
/// let mut app = Blank::new();
/// app.get("/", move |_, response: &mut BlankRes| {
///     response.text(greeting.clone());
/// });
/// ```
pub type BlankView = fn(rq: &BlankReq, out: &mut BlankRes);

// Each output type stores a hardcoded string for now.
// Generates one small, owned response-body wrapper for a fixed media type.
//
// The macro is deliberately private: it is an implementation tool, not a macro
// exposed to applications. For each invocation it emits a public struct containing a
// `String`, a constructor accepting anything convertible into `String`, a borrowed
// `content()` accessor, and an associated `CONTENT_TYPE` constant. Keeping the three
// textual output wrappers structurally identical avoids repeating their constructor
// and accessor implementations while allowing `BlankBody` to retain the selected
// content type through its enum variant.
//
// The invocations below create `BlankJSON`, `BlankHTML`, and `BlankText`. They differ
// only in the content type constant supplied to the macro. These wrappers own text;
// binary response data is represented separately by `BlankBody::Binary(Vec<u8>)`.
//
// Conceptual examples of the generated API:
// - `BlankJSON::new(r#"{"ok":true}"#)` stores JSON text and reports the JSON media type.
// - `BlankHTML::new("<h1>Hi</h1>")` stores markup and reports the HTML media type.
// - `BlankText::new("hello")` stores ordinary text and reports the plain-text media type.
macro_rules! blank_output {
    ($name:ident, $content_type:expr) => {
        /// An owned textual response body generated by Blank's internal output-type macro.
        ///
        /// Each generated wrapper stores its response content as a `String` and
        /// associates that content with a fixed media type through `CONTENT_TYPE`.
        /// The wrapper does not serialize arbitrary Rust values and does not validate
        /// that the string is syntactically valid for its media type. For example,
        /// the JSON wrapper expects its caller to supply JSON text; it does not turn a
        /// struct into JSON. The HTML wrapper likewise stores markup as supplied.
        ///
        /// The constructor accepts `impl Into<String>`, so both string slices and
        /// owned strings can be used. `content()` returns a borrowed view of the
        /// stored text. The wrapper is used internally by `BlankBody` to distinguish
        /// JSON, HTML, and plain-text responses while keeping the body owned.
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $name {
            // This owned String stores the textual payload exactly as supplied. The
            // generated wrapper selects its default Content-Type; the payload is not
            // parsed or validated by this storage type.
            content: String,
        }

        impl $name {
            /// Creates a wrapper containing the supplied textual response content.
            ///
            /// The argument is converted into an owned `String` and stored without
            /// parsing, escaping, validation, or serialization. The wrapper's type and
            /// associated `CONTENT_TYPE` constant determine the default media type; the
            /// constructor does not infer a type from the supplied text.
            ///
            /// Examples of the generated constructors are `BlankJSON::new("{}")`,
            /// `BlankHTML::new("<p>text</p>")`, and `BlankText::new("text")`.
            pub fn new(content: impl Into<String>) -> Self {
                Self {
                    content: content.into(),
                }
            }

            /// Borrows the exact text stored in this output wrapper.
            ///
            /// The returned string slice is tied to the borrow of the wrapper and does
            /// not allocate a new string. It contains the value supplied to `new`; no
            /// formatting, JSON serialization, HTML escaping, or content conversion is
            /// applied by this accessor.
            ///
            /// For example, a wrapper created with `BlankText::new("hello")` returns
            /// `"hello"`, while a JSON wrapper returns the JSON text supplied by its caller.
            pub fn content(&self) -> &str {
                &self.content
            }

            /// The default media type associated with this generated wrapper.
            ///
            /// The macro invocation supplies this constant. `BlankJSON`, `BlankHTML`,
            /// and `BlankText` therefore expose different media types even though their
            /// storage and methods have the same shape. The response serializer uses
            /// the associated default unless `BlankRes::content_type` supplies an
            /// explicit override.
            pub const CONTENT_TYPE: &'static str = $content_type;
        }
    };
}

blank_output!(BlankJSON, CONTENT_TYPE_JSON);
blank_output!(BlankHTML, CONTENT_TYPE_HTML);
blank_output!(BlankText, CONTENT_TYPE_TEXT);

/// Internal representation of the body selected for a [`BlankRes`].
///
/// The enum keeps the body representation and its default media type together. Textual
/// variants wrap their content in a dedicated output type, allowing JSON, HTML, and
/// plain text to retain distinct default content types. Binary and streaming variants
/// default to `application/octet-stream`.
///
/// This type is private because callers configure response bodies through
/// [`BlankRes::json`], [`BlankRes::html`], [`BlankRes::text`], [`BlankRes::binary`],
/// and [`BlankRes::stream`];
/// they do not need to construct or match this enum directly. The methods below are the
/// common internal interface used by the response serializer.
///
/// # Representation examples
///
/// - A call to `response.json(r#"{"ok":true}"#)` selects `BlankBody::Json`.
/// - A call to `response.html("<p>hello</p>")` selects `BlankBody::Html`.
/// - A call to `response.text("hello")` selects `BlankBody::Text`.
/// - A call to `response.binary(vec![0, 1, 2])` selects `BlankBody::Binary`.
/// - A call to `response.stream(chunks)` selects `BlankBody::Stream`.
///
/// These are descriptions of the internal variants; application code should use the
/// `BlankRes` methods rather than the private enum directly.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BlankBody {
    /// Text stored as JSON, using the JSON wrapper's default media type.
    Json(BlankJSON),
    /// Markup stored as HTML, using the HTML wrapper's default media type.
    Html(BlankHTML),
    /// Ordinary UTF-8 text, using the plain-text wrapper's default media type.
    Text(BlankText),
    /// Arbitrary bytes, using `application/octet-stream` unless overridden on `BlankRes`.
    Binary(Vec<u8>),
    /// Lazily produced chunks, framed by the response writer using chunked encoding.
    Stream(StreamBody),
}

#[derive(Clone)]
struct StreamBody(Arc<Mutex<Box<dyn Iterator<Item = Vec<u8>> + Send>>>);

impl StreamBody {
    fn new(iterator: impl Iterator<Item = Vec<u8>> + Send + 'static) -> Self {
        Self(Arc::new(Mutex::new(Box::new(iterator))))
    }

    fn next_chunk(&self) -> Option<Vec<u8>> {
        self.0
            .lock()
            .expect("stream response iterator mutex was poisoned")
            .next()
    }
}

impl fmt::Debug for StreamBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("StreamBody").finish_non_exhaustive()
    }
}

impl PartialEq for StreamBody {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for StreamBody {}

fn encode_sse_event(data: String) -> Vec<u8> {
    let normalized = data.replace("\r\n", "\n").replace('\r', "\n");
    let mut event = Vec::with_capacity(normalized.len() + 16);
    for line in normalized.split('\n') {
        event.extend_from_slice(b"data: ");
        event.extend_from_slice(line.as_bytes());
        event.extend_from_slice(b"\r\n");
    }
    event.extend_from_slice(b"\r\n");
    event
}

impl BlankBody {
    /// Returns the selected body as bytes for HTTP serialization.
    ///
    /// Textual variants expose the UTF-8 bytes of their stored `String`; the binary
    /// variant already contains bytes and is returned without an encoding conversion.
    /// Streaming bodies return an empty slice because their iterator is consumed by
    /// the socket writer. Other returned slices borrow the enum's stored content, so
    /// serialization can write it without making another body copy.
    ///
    /// Internal examples:
    /// - `Text("hello")` yields the bytes for `hello`.
    /// - `Binary(vec![0, 255])` yields those exact two bytes, including the non-text byte.
    /// - A streaming body yields an empty slice until its iterator is written.
    fn content(&self) -> &[u8] {
        match self {
            Self::Json(content) => content.content().as_bytes(),
            Self::Html(content) => content.content().as_bytes(),
            Self::Text(content) => content.content().as_bytes(),
            Self::Binary(content) => content,
            Self::Stream(_) => &[],
        }
    }

    /// Returns the default media type implied by the active body variant.
    ///
    /// JSON, HTML, and text variants use the constants attached to their corresponding
    /// generated output wrappers. Binary and streaming bodies use the octet-stream constant. A
    /// `BlankRes` may separately carry a custom content type; in that case
    /// [`BlankRes::response_content_type`] selects the override instead of this default.
    ///
    /// Internal examples:
    /// - A JSON body defaults to the JSON media type.
    /// - A binary body defaults to `application/octet-stream`.
    /// - A later response-level content-type override takes precedence at serialization.
    fn content_type(&self) -> &'static str {
        match self {
            Self::Json(_) => BlankJSON::CONTENT_TYPE,
            Self::Html(_) => BlankHTML::CONTENT_TYPE,
            Self::Text(_) => BlankText::CONTENT_TYPE,
            Self::Binary(_) => CONTENT_TYPE_OCTET_STREAM,
            Self::Stream(_) => CONTENT_TYPE_OCTET_STREAM,
        }
    }

    fn stream(&self) -> Option<StreamBody> {
        match self {
            Self::Stream(stream) => Some(stream.clone()),
            _ => None,
        }
    }
}

/// A mutable builder for the HTTP response returned by a [`BlankView`].
///
/// A view receives `&mut BlankRes` and configures the response without writing directly
/// to the network. The builder stores four pieces of response state: a status string,
/// a body representation, additional headers, and an optional content-type override.
/// Once the view returns, the server serializes that state into an HTTP response.
///
/// A newly created response has status `200 OK`, an empty plain-text body, and no
/// additional headers. Calling a body setter replaces the previous body. `json`,
/// `html`, and `text` select their corresponding default media types; `binary` and
/// `stream` select octet-stream. Calling `content_type` overrides the media type used
/// during output.
/// The response methods return `&mut Self`, so configuration calls can be chained.
///
/// Header helpers normalize accepted names to lowercase. `header` appends a value,
/// while `set_header` replaces all values for that name. Invalid header names or values
/// are ignored rather than added. Cookie helpers use the same response-header storage
/// and apply the default cookie attributes documented below.
///
/// # Examples
///
/// A simple textual response:
///
/// ```
/// use blank_web::{BlankReq, BlankRes};
/// fn hello(_request: &BlankReq, response: &mut BlankRes) {
///     response.ok().text("Hello!");
/// }
/// ```
///
/// A JSON response with a custom header and an explicit status:
///
/// ```
/// use blank_web::{BlankReq, BlankRes};
/// fn api(_request: &BlankReq, response: &mut BlankRes) {
///     response.status("201 Created")
///         .json(r#"{"created":true}"#)
///         .header("X-API-Version", "1");
/// }
/// ```
///
/// A binary response can be supplied as a byte vector:
///
/// ```
/// use blank_web::{BlankReq, BlankRes};
/// fn download(_request: &BlankReq, response: &mut BlankRes) {
///     response.binary(vec![0x42, 0x4c, 0x41, 0x4e, 0x4b]);
/// }
/// ```
///
/// The `json` method accepts JSON text, not a Rust value to be serialized. Serialize a
/// value before passing its resulting string to this builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlankRes {
    /// Status-line value retained for serialization. The builder does not parse this
    /// string, so callers of `status` are responsible for supplying a valid value.
    status: &'static str,

    /// Response payload and its default media type. Text and binary variants remain
    /// distinct; stream variants hold an iterator consumed by the socket writer.
    body: BlankBody,

    /// Additional application-configured response headers. Keys are lowercase and
    /// repeated values are stored in vectors; standard framing headers are generated
    /// separately by the response serializer.
    headers: BlankHeaders,

    /// Optional media-type override. When absent, the active body variant supplies
    /// the default; a valid `content_type` call sets this override.
    content_type: Option<String>,
}

impl BlankRes {
    /// Creates an empty response builder with the default response state.
    ///
    /// The initial status is `200 OK`, the body is an empty plain-text body, the header
    /// map is empty, and there is no custom content-type override. A view normally
    /// receives a builder that the server has already created, but `new()` is available
    /// when application code needs to prepare a standalone response value.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let response = BlankRes::new();
    /// assert_eq!(response.body(), b"");
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.text("ready");
    /// assert_eq!(response.body(), b"ready");
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the response body with the supplied JSON text.
    ///
    /// This method stores the string as JSON output and clears any previous custom
    /// content-type override so the JSON media type becomes active. It does not serialize
    /// a Rust value and does not validate the supplied string as JSON. The caller must
    /// provide syntactically valid JSON when a valid JSON response is required. Use a
    /// serializer such as `serde_json` in application code, then pass its resulting text
    /// to this method.
    ///
    /// Because this replaces the body, any earlier text, HTML, or binary content is
    /// discarded. Existing status and response headers are preserved.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.json(r#"{"message":"hello"}"#);
    /// assert_eq!(response.body(), br#"{"message":"hello"}"#);
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// let serialized = format!(r#"{{"count":{}}}"#, 3);
    /// response.status("200 OK").json(serialized);
    /// assert!(response.response_content_type().starts_with("application/json"));
    /// ```
    pub fn json(&mut self, content: impl Into<String>) -> &mut Self {
        self.body = BlankBody::Json(BlankJSON::new(content));
        self.content_type = None;
        self
    }

    /// Replaces the response body with the supplied HTML text.
    ///
    /// The supplied content is stored as-is; Blank does not escape it, sanitize it, or
    /// validate that it is well-formed HTML. The method selects the HTML media type by
    /// default and clears any custom content-type override that was previously set.
    /// The current status and additional headers remain unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.html("<!doctype html><h1>Welcome</h1>");
    /// assert!(response.response_content_type().starts_with("text/html"));
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.status("200 OK").html("<main>Dashboard</main>");
    /// assert!(response.body().starts_with(b"<main>"));
    /// ```
    pub fn html(&mut self, content: impl Into<String>) -> &mut Self {
        self.body = BlankBody::Html(BlankHTML::new(content));
        self.content_type = None;
        self
    }

    /// Replaces the response body with plain UTF-8 text.
    ///
    /// The content is stored exactly as the supplied string. This method selects the
    /// default plain-text media type and clears a previously selected custom content
    /// type. It does not modify the response status or other headers. Use `binary` when
    /// the payload is arbitrary bytes rather than UTF-8 text.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.text("The service is ready");
    /// assert_eq!(response.body(), b"The service is ready");
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.status("404 Not Found").text("No such page");
    /// assert_eq!(response.body(), b"No such page");
    /// ```
    pub fn text(&mut self, content: impl Into<String>) -> &mut Self {
        self.body = BlankBody::Text(BlankText::new(content));
        self.content_type = None;
        self
    }

    /// Replaces the response body with arbitrary bytes.
    ///
    /// Unlike the textual body methods, this method does not interpret or convert the
    /// payload as UTF-8. The bytes are retained exactly and the response content type is
    /// set to `application/octet-stream`. The status and additional response headers are
    /// preserved. A later call to `content_type` can override the default media type.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.binary(vec![0, 1, 2, 255]);
    /// assert_eq!(response.body(), &[0, 1, 2, 255]);
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// let bytes: Vec<u8> = b"FILE".to_vec();
    /// response.binary(bytes).header("X-Download", "yes");
    /// assert_eq!(response.body(), b"FILE");
    /// ```
    pub fn binary(&mut self, content: impl Into<Vec<u8>>) -> &mut Self {
        self.body = BlankBody::Binary(content.into());
        self.content_type = Some(CONTENT_TYPE_OCTET_STREAM.to_string());
        self
    }

    /// Streams lazily produced byte chunks using HTTP chunked transfer encoding.
    ///
    /// The iterator is consumed only after the response headers have been written.
    /// Each non-empty item becomes one HTTP chunk; empty items are skipped, and the
    /// server writes the terminating chunk when the iterator ends. This avoids
    /// buffering the complete response in memory. The default content type is
    /// `application/octet-stream`; call [`BlankRes::content_type`] to override it.
    ///
    /// Calling this method replaces any previously configured body and clears a prior
    /// custom content type. The iterator must be owned and `Send + 'static` because
    /// responses may be moved to runtime workers. It is synchronous: use short,
    /// non-blocking iterator steps, and do not perform blocking I/O inside it. Cloning
    /// a response shares the iterator's progress.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    ///
    /// let mut response = BlankRes::new();
    /// response.stream([b"first ".to_vec(), b"second".to_vec()]);
    /// assert!(response.body().is_empty());
    /// assert_eq!(response.response_content_type(), "application/octet-stream");
    /// ```
    pub fn stream<I, B>(&mut self, chunks: I) -> &mut Self
    where
        I: IntoIterator<Item = B>,
        I::IntoIter: Send + 'static,
        B: Into<Vec<u8>> + Send + 'static,
    {
        self.body = BlankBody::Stream(StreamBody::new(
            chunks.into_iter().map(|chunk| chunk.into()),
        ));
        self.content_type = None;
        self
    }

    /// Streams data-only Server-Sent Events.
    ///
    /// Each iterator item becomes one SSE event with a `data:` field. Newline
    /// characters inside an item produce additional `data:` lines, and CRLF/CR line
    /// endings are normalized. The response uses `text/event-stream; charset=utf-8`,
    /// sets `Cache-Control: no-cache`, and is sent with chunked transfer encoding.
    /// Use [`BlankRes::stream`] when each iterator item should be an opaque HTTP chunk
    /// rather than an SSE event.
    ///
    /// The iterator is consumed lazily as described by [`BlankRes::stream`]. Items
    /// must be owned and thread-safe for the lifetime of the response.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    ///
    /// let mut response = BlankRes::new();
    /// response.sse(["connected".to_string(), "ready".to_string()]);
    /// assert_eq!(
    ///     response.response_content_type(),
    ///     "text/event-stream; charset=utf-8"
    /// );
    /// assert!(response.body().is_empty());
    /// ```
    pub fn sse<I, B>(&mut self, events: I) -> &mut Self
    where
        I: IntoIterator<Item = B>,
        I::IntoIter: Send + 'static,
        B: Into<String> + Send + 'static,
    {
        self.stream(
            events
                .into_iter()
                .map(|event| encode_sse_event(event.into())),
        );
        self.content_type("text/event-stream; charset=utf-8")
            .set_header("Cache-Control", "no-cache")
    }

    /// Replaces the HTTP status line value used when the response is serialized.
    ///
    /// The argument is a static string so the response can retain it without allocating
    /// or owning a dynamic status value. The method does not parse or validate the
    /// string; callers should supply a valid HTTP status representation, including the
    /// numeric code and reason phrase expected by this implementation. Setting a status
    /// does not change the body or headers.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.status("202 Accepted").text("queued");
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// const CUSTOM_STATUS: &str = "418 I'm a teapot";
    /// let mut response = BlankRes::new();
    /// response.status(CUSTOM_STATUS);
    /// ```
    pub fn status(&mut self, status: &'static str) -> &mut Self {
        self.status = status;
        self
    }

    /// Sets the response status to `200 OK` without changing the body or headers.
    ///
    /// This is a named convenience wrapper around [`BlankRes::status`]. It is useful
    /// when a handler wants to make the successful status explicit while continuing to
    /// configure the response through the same chain of mutable builder methods.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.ok().text("done");
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.ok().json(r#"{"ok":true}"#).header("X-Result", "success");
    /// ```
    pub fn ok(&mut self) -> &mut Self {
        self.status(HTTP_OK)
    }

    /// Sets the response status to `201 Created` without changing the body or headers.
    ///
    /// Use this for a successful operation that created a resource. The method only
    /// sets the status; it does not create a resource, construct a `Location` header, or
    /// choose the response body. Those remain the responsibility of the view.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.created().json(r#"{"id":42}"#);
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.created().header("Location", "/items/42").text("created");
    /// ```
    pub fn created(&mut self) -> &mut Self {
        self.status(HTTP_CREATED)
    }

    /// Sets `204 No Content` and replaces the current body with an empty text body.
    ///
    /// The helper changes both status and body. It does not remove previously added
    /// response headers. The resulting body is empty; the serializer still constructs
    /// its normal response headers, including a content length and the selected
    /// content type. Use this when the operation succeeded and the client does not need
    /// a response representation.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.no_content();
    /// assert!(response.body().is_empty());
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Operation", "deleted").no_content();
    /// assert!(response.body().is_empty());
    /// ```
    pub fn no_content(&mut self) -> &mut Self {
        self.status(HTTP_NO_CONTENT).text("")
    }

    /// Sets `400 Bad Request` and the framework's standard bad-request text body.
    ///
    /// Use this when the handler cannot process the request because its application-level
    /// input is invalid. This helper replaces the current body with the predefined
    /// error text but preserves additional headers that were already added.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.bad_request();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Validation", "failed").bad_request();
    /// ```
    pub fn bad_request(&mut self) -> &mut Self {
        self.status(HTTP_BAD_REQUEST).text(BODY_BAD_REQUEST)
    }

    /// Sets `401 Unauthorized` and the framework's standard unauthorized text body.
    ///
    /// This helper selects the status and predefined body only. It does not implement
    /// authentication, validate credentials, or automatically add a `WWW-Authenticate`
    /// challenge. If an application requires additional authentication headers, add
    /// them explicitly with a response header method.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.unauthorized();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("WWW-Authenticate", "Bearer").unauthorized();
    /// ```
    pub fn unauthorized(&mut self) -> &mut Self {
        self.status(HTTP_UNAUTHORIZED).text(BODY_UNAUTHORIZED)
    }

    /// Sets `403 Forbidden` and the framework's standard forbidden text body.
    ///
    /// Use this when the request is understood but the application will not permit the
    /// requested operation. The helper does not perform authorization checks; the view
    /// must make that decision before calling it. Existing additional headers are
    /// retained while the body is replaced.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.forbidden();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Access", "denied").forbidden();
    /// ```
    pub fn forbidden(&mut self) -> &mut Self {
        self.status(HTTP_FORBIDDEN).text(BODY_FORBIDDEN)
    }

    /// Sets `404 Not Found` and the framework's standard not-found text body.
    ///
    /// Use this when the requested application resource or route is not available. A
    /// missing registered route is also handled by the server internally with this
    /// status, but a view may use the helper when a route exists and a more specific
    /// resource does not. The helper replaces the body and retains other headers.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.not_found();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Resource", "missing").not_found();
    /// ```
    pub fn not_found(&mut self) -> &mut Self {
        self.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND)
    }

    /// Sets `405 Method Not Allowed` and the framework's standard error body.
    ///
    /// This helper is for a request method that is not permitted for the selected
    /// resource. It does not automatically add an `Allow` header; add one explicitly if
    /// the application wants to advertise accepted methods. The method replaces the
    /// body while preserving the other response headers.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.method_not_allowed();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("Allow", "GET").method_not_allowed();
    /// ```
    pub fn method_not_allowed(&mut self) -> &mut Self {
        self.status(HTTP_METHOD_NOT_ALLOWED)
            .text(BODY_METHOD_NOT_ALLOWED)
    }

    /// Sets `408 Request Timeout` and the framework's standard timeout text body.
    ///
    /// This is a response-builder convenience for application-level timeout decisions.
    /// The low-level request reader also uses a corresponding status when it cannot
    /// receive the complete request within its configured absolute deadline. Calling
    /// this method does not change any socket timeout.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.request_timeout();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Timeout-Source", "application").request_timeout();
    /// ```
    pub fn request_timeout(&mut self) -> &mut Self {
        self.status(HTTP_REQUEST_TIMEOUT).text(BODY_REQUEST_TIMEOUT)
    }

    /// Sets `500 Internal Server Error` and the framework's standard error body.
    ///
    /// Use this when the handler cannot complete an otherwise valid request because of
    /// an unexpected application-side failure. The helper does not log the failure or
    /// expose an error object; applications should record diagnostic details separately
    /// and avoid returning sensitive internal information to clients.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.internal_server_error();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Error-Class", "internal").internal_server_error();
    /// ```
    pub fn internal_server_error(&mut self) -> &mut Self {
        self.status(HTTP_INTERNAL_SERVER_ERROR)
            .text(BODY_INTERNAL_SERVER_ERROR)
    }

    /// Configures a `301 Moved Permanently` redirect to `location`.
    ///
    /// The location is first converted into a `String` and checked with the same
    /// response-header value validation used by header helpers. Values containing a
    /// carriage return or line feed are rejected; in that case the response is left
    /// unchanged. For a valid location, the method sets the 301 status, replaces the
    /// `Location` header with the supplied value, and selects an empty text body.
    ///
    /// A permanent redirect communicates that the resource has moved to a stable new
    /// location. It does not contact or verify the destination.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.permanent_redirect("/new-location");
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.permanent_redirect("https://example.com/docs");
    /// ```
    pub fn permanent_redirect(&mut self, location: impl Into<String>) -> &mut Self {
        let location = location.into();

        if !is_valid_header_value(&location) {
            return self;
        }

        self.status(HTTP_MOVED_PERMANENTLY)
            .set_header(HTTP_RESPONSE_LOCATION, location)
            .text("")
    }

    /// Sets `413 Content Too Large` and the framework's standard body.
    ///
    /// This helper is useful when application-level validation determines that a
    /// payload is too large. The request reader separately enforces its configured
    /// maximum HTTP body size before a view is called. Calling this method changes the
    /// response status and body but does not change those parser limits.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.payload_too_large();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Limit", "application-defined").payload_too_large();
    /// ```
    pub fn payload_too_large(&mut self) -> &mut Self {
        self.status(HTTP_PAYLOAD_TOO_LARGE)
            .text(BODY_CONTENT_TOO_LARGE)
    }

    /// Sets `429 Too Many Requests` and the framework's standard body.
    ///
    /// Use this when application logic decides that a client has exceeded a request
    /// quota. The method does not implement rate limiting, track client identities, or
    /// add a `Retry-After` header automatically. Applications may add such metadata
    /// separately with [`BlankRes::header`].
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.too_many_requests();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("Retry-After", "30").too_many_requests();
    /// ```
    pub fn too_many_requests(&mut self) -> &mut Self {
        self.status(HTTP_TOO_MANY_REQUESTS)
            .text(BODY_TOO_MANY_REQUESTS)
    }

    /// Sets `502 Bad Gateway` and the framework's standard body.
    ///
    /// This helper is intended for an application acting as a gateway when an upstream
    /// service returns an unusable response. It does not make an upstream request or
    /// interpret upstream errors; it only configures the response sent by Blank.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.bad_gateway();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Upstream", "unavailable").bad_gateway();
    /// ```
    pub fn bad_gateway(&mut self) -> &mut Self {
        self.status(HTTP_BAD_GATEWAY).text(BODY_BAD_GATEWAY)
    }

    /// Sets `504 Gateway Timeout` and the framework's standard body.
    ///
    /// Use this when an upstream dependency or gateway operation fails to complete in
    /// the time allowed by application logic. This is distinct from the server's own
    /// request-read and response-write deadlines; this helper only changes the response
    /// builder and does not alter any network timeout.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.gateway_timeout();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Upstream-Timeout", "true").gateway_timeout();
    /// ```
    pub fn gateway_timeout(&mut self) -> &mut Self {
        self.status(HTTP_GATEWAY_TIMEOUT).text(BODY_GATEWAY_TIMEOUT)
    }

    /// Sets `503 Service Unavailable` and the framework's standard body.
    ///
    /// Use this when the application cannot currently handle the request. The listener
    /// also emits a small 503 response when the active worker limit has been reached.
    /// Calling this method in a view does not change the worker limit or stop the server.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.service_unavailable();
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("Retry-After", "60").service_unavailable();
    /// ```
    pub fn service_unavailable(&mut self) -> &mut Self {
        self.status(HTTP_SERVICE_UNAVAILABLE)
            .text(BODY_SERVICE_UNAVAILABLE)
    }

    /// Overrides the media type written for the current response body.
    ///
    /// The supplied value is stored as a custom content-type string. Carriage returns
    /// and line feeds are rejected to prevent the value from introducing additional
    /// response-header lines. Other syntax is not parsed or validated, so callers should
    /// supply a valid media type and any intended parameters. The override remains in
    /// effect until a textual body setter (`json`, `html`, or `text`) clears it, or until
    /// another valid call replaces it. `binary` sets its own octet-stream type.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.text("hello").content_type("text/plain; charset=utf-8");
    /// assert_eq!(response.response_content_type(), "text/plain; charset=utf-8");
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.binary(vec![1, 2, 3]).content_type("application/custom-format");
    /// assert_eq!(response.response_content_type(), "application/custom-format");
    /// ```
    pub fn content_type(&mut self, content_type: impl Into<String>) -> &mut Self {
        let content_type = content_type.into();

        // Reject line breaks so a content type cannot inject headers.
        if !content_type.contains('\r') && !content_type.contains('\n') {
            self.content_type = Some(content_type);
        }

        self
    }

    /// Appends one additional response-header value.
    ///
    /// Header names are validated and normalized to lowercase before storage. Values
    /// are rejected when they contain carriage returns or line feeds. If either part is
    /// invalid, the method leaves the header map unchanged and returns the builder so a
    /// chain can continue. If the name already exists, the new value is appended rather
    /// than replacing earlier values. This is appropriate for headers that may occur
    /// repeatedly, including `Set-Cookie`.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Trace", "first").header("X-Trace", "second");
    /// assert_eq!(response.header_values("x-trace").unwrap().len(), 2);
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("Cache-Control", "no-store");
    /// assert_eq!(response.header_values("CACHE-CONTROL").unwrap()[0], "no-store");
    /// ```
    pub fn header(&mut self, name: impl Into<String>, value: impl Into<String>) -> &mut Self {
        let name = name.into();
        let value = value.into();

        if !is_valid_header_name(&name) || !is_valid_header_value(&value) {
            return self;
        }

        self.headers
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push(value);

        self
    }

    /// Adds a response-header value using the same behavior as [`BlankRes::header`].
    ///
    /// This plural spelling is an alias retained alongside the singular method. It
    /// performs the same name/value validation, lowercase normalization, and append
    /// behavior; it does not accept a map or replace an existing value. Use
    /// [`BlankRes::set_header`] when replacement is intended.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.headers("X-Mode", "safe");
    /// assert_eq!(response.header_values("x-mode").unwrap()[0], "safe");
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.headers("Vary", "Accept").headers("Vary", "Origin");
    /// assert_eq!(response.header_values("vary").unwrap().len(), 2);
    /// ```
    pub fn headers(&mut self, name: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.header(name, value)
    }

    /// Replaces all stored values for a response header with one value.
    ///
    /// The name and value undergo the same validation as [`BlankRes::header`]. On
    /// success, the name is normalized to lowercase and its map entry is replaced with
    /// a one-element vector. If validation fails, the existing header values are left
    /// untouched. This method is useful for singleton headers or when a prior appended
    /// value must be replaced.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Mode", "old").set_header("X-Mode", "new");
    /// assert_eq!(response.header_values("x-mode").unwrap()[0], "new");
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.set_header("Content-Language", "en");
    /// assert_eq!(response.header_values("content-language").unwrap()[0], "en");
    /// ```
    pub fn set_header(&mut self, name: impl Into<String>, value: impl Into<String>) -> &mut Self {
        let name = name.into();
        let value = value.into();

        if !is_valid_header_name(&name) || !is_valid_header_value(&value) {
            return self;
        }

        self.headers.insert(name.to_ascii_lowercase(), vec![value]);
        self
    }

    /// Removes every stored value for the named response header.
    ///
    /// The supplied name is converted to lowercase before removal, matching the
    /// normalization used when headers are added. Removing a header that is not present
    /// is harmless. The method does not affect the internally generated standard
    /// headers such as content length or connection; it operates on the additional
    /// header map configured by the application.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Debug", "1").remove_header("x-debug");
    /// assert!(response.header_values("X-Debug").is_none());
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Trace", "a").header("X-Trace", "b");
    /// response.remove_header("X-TRACE");
    /// assert!(response.header_values("x-trace").is_none());
    /// ```
    pub fn remove_header(&mut self, name: &str) -> &mut Self {
        self.headers.remove(&name.to_ascii_lowercase());
        self
    }

    /// Returns every additional response-header value stored under `name`.
    ///
    /// Header names are normalized to lowercase when inserted, and the lookup performs
    /// the same normalization. A present name returns a borrowed slice of its values;
    /// an absent name returns `None`. This method inspects the user-configured header
    /// map, not the standard headers that the serializer constructs automatically.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.header("X-Tag", "one").header("X-Tag", "two");
    /// assert_eq!(response.header_values("x-tag").unwrap().len(), 2);
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let response = BlankRes::new();
    /// assert!(response.header_values("x-missing").is_none());
    /// ```
    pub fn header_values(&self, name: &str) -> Option<&[String]> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(Vec::as_slice)
    }

    /// Adds a simple `Set-Cookie` response header.
    ///
    /// The cookie name and value are validated before the header is created. Names use
    /// the HTTP token-character validation used for header names. Values reject control
    /// characters, spaces, commas, and semicolons so they can safely fit this simple
    /// `name=value` format. Invalid input is ignored and leaves the response unchanged.
    ///
    /// A valid cookie is appended as a `Set-Cookie` value and receives the default
    /// attributes defined by the constants module: `Path=/`, `HttpOnly`, and
    /// `SameSite=Lax`. This helper does not provide a general cookie builder for
    /// expiration, domain, secure transport, or custom attributes. For those cases,
    /// supply a carefully constructed value through [`BlankRes::header`].
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.cookie("session", "abc123");
    /// assert!(response.header_values("set-cookie").is_some());
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.cookie("theme", "dark").cookie("language", "en");
    /// assert_eq!(response.header_values("set-cookie").unwrap().len(), 2);
    /// ```
    pub fn cookie(&mut self, name: impl Into<String>, value: impl Into<String>) -> &mut Self {
        let name = name.into();
        let value = value.into();

        if !is_valid_cookie_name(&name) || !is_valid_cookie_value(&value) {
            return self;
        }

        self.header(
            HTTP_RESPONSE_SET_COOKIE,
            format!("{}={}; {}", name, value, COOKIE_DEFAULT_ATTRIBUTES),
        )
    }

    /// Adds a `Set-Cookie` value intended to expire a cookie with the supplied name.
    ///
    /// The cookie name is validated before use. A valid name is added with an empty
    /// value and the predefined clearing attributes, which instruct the browser to
    /// remove the matching cookie. An invalid name is ignored. The helper does not
    /// inspect or remove a cookie from the current request; it only configures the
    /// response header that the browser will receive.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.clear_cookie("session");
    /// assert!(response.header_values("set-cookie").is_some());
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.cookie("theme", "dark").clear_cookie("theme");
    /// assert_eq!(response.header_values("set-cookie").unwrap().len(), 2);
    /// ```
    pub fn clear_cookie(&mut self, name: impl Into<String>) -> &mut Self {
        let name = name.into();

        if !is_valid_cookie_name(&name) {
            return self;
        }

        self.header(
            HTTP_RESPONSE_SET_COOKIE,
            format!("{}=; {}", name, COOKIE_CLEAR_ATTRIBUTES),
        )
    }

    /// Configures a temporary `302 Found` redirect to `location`.
    ///
    /// The location value is checked for carriage returns and line feeds before any
    /// response state is changed. If it is rejected, the response remains exactly as it
    /// was. For a valid value, this method sets the 302 status, replaces the `Location`
    /// header, and uses an empty text body. The destination is not fetched or verified.
    ///
    /// Use this for a temporary redirect; use [`BlankRes::permanent_redirect`] when the
    /// move is intended to be permanent.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.redirect("/login");
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.redirect("https://example.com/continue");
    /// ```
    pub fn redirect(&mut self, location: impl Into<String>) -> &mut Self {
        let location = location.into();

        if !is_valid_header_value(&location) {
            return self;
        }

        self.status(HTTP_FOUND)
            .set_header(HTTP_RESPONSE_LOCATION, location)
            .text("")
    }

    /// Returns the current response body as bytes.
    ///
    /// Textual response variants are exposed as their UTF-8 bytes; the binary variant
    /// is exposed unchanged. A streaming response returns an empty slice because its
    /// iterator is consumed only when the server writes the response. The slice borrows
    /// the response and does not include HTTP headers or the status line.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.text("ok");
    /// assert_eq!(response.body(), b"ok");
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.binary(vec![0, 255]);
    /// assert_eq!(response.body(), &[0, 255]);
    /// ```
    pub fn body(&self) -> &[u8] {
        self.body.content()
    }

    /// Returns the media type that will be used when this response body is serialized.
    ///
    /// If a custom content type was accepted through [`BlankRes::content_type`], that
    /// value is returned. Otherwise, the method returns the default associated with the
    /// active body variant: JSON, HTML, plain text, or octet-stream for binary and
    /// streaming bodies.
    /// The returned string is borrowed from the response or from a static constant.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.json(r#"{"ok":true}"#);
    /// assert!(response.response_content_type().starts_with("application/json"));
    /// ```
    ///
    /// ```
    /// use blank_web::BlankRes;
    /// let mut response = BlankRes::new();
    /// response.text("data").content_type("text/plain; charset=utf-8");
    /// assert_eq!(response.response_content_type(), "text/plain; charset=utf-8");
    /// ```
    pub fn response_content_type(&self) -> &str {
        self.content_type
            .as_deref()
            .unwrap_or_else(|| self.body.content_type())
    }
}

/// Provides the same initial state as [`BlankRes::new`].
///
/// The default response is `200 OK` with an empty text body, no additional headers,
/// and no custom content-type override. This makes `BlankRes` usable with ordinary
/// Rust default construction as well as the explicit constructor.
///
/// # Examples
///
/// ```
/// use blank_web::BlankRes;
/// let response = BlankRes::default();
/// assert!(response.body().is_empty());
/// ```
///
/// ```
/// use blank_web::BlankRes;
/// let mut response = BlankRes::default();
/// response.ok().text("ready");
/// assert_eq!(response.body(), b"ready");
/// ```
impl Default for BlankRes {
    /// Returns the initial empty response state.
    ///
    /// The resulting builder is equivalent to `BlankRes::new()`: it has the default
    /// success status, an empty text body, no additional headers, and no media-type
    /// override. The response can then be configured with the ordinary builder methods.
    ///
    /// Examples: `BlankRes::default().text("ready")` creates a text response, while
    /// `BlankRes::default().no_content()` configures an empty 204 response.
    fn default() -> Self {
        Self {
            status: HTTP_OK,
            body: BlankBody::Text(BlankText::new("")),
            headers: HashMap::new(),
            content_type: None,
        }
    }
}

/// Checks whether a string contains only the HTTP token characters accepted for a field name.
///
/// The empty string is rejected. Every byte must be ASCII alphanumeric or one of the
/// punctuation characters listed by the HTTP token grammar in this implementation.
/// Non-ASCII bytes, spaces, separators such as `:`, and control characters fail the
/// check. This helper validates the name before it is inserted into the response map;
/// the request parser uses the same rule for incoming fields.
///
/// Internal examples:
/// - `content-type` and `X_Request_Id` pass because their bytes are allowed.
/// - `Bad Header`, `name:value`, and an empty name fail validation.
fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

/// Rejects response-header values containing carriage returns or line feeds.
///
/// These line-ending bytes are disallowed because a header value is serialized directly
/// into an HTTP header line. Accepting them could let a value terminate the current
/// field and inject another header or alter the message boundary. This helper does not
/// validate the complete grammar of every individual header value; it enforces the
/// newline restriction needed by this serializer.
///
/// Internal examples:
/// - `application/json; charset=utf-8` is accepted.
/// - A value containing `\r` or `\n` is rejected.
fn is_valid_header_value(value: &str) -> bool {
    !value.contains('\r') && !value.contains('\n')
}

/// Applies the header-token name rule to a cookie name.
///
/// The simple cookie helper writes the name into a `Set-Cookie` header, so it reuses
/// the conservative token validation performed by [`is_valid_header_name`]. This
/// rejects empty names, whitespace, separators, and non-token bytes. It does not
/// implement a separate cookie-name grammar beyond that shared validation.
///
/// Internal examples:
/// - `session_id` is accepted.
/// - `session id` and an empty name are rejected.
fn is_valid_cookie_name(name: &str) -> bool {
    is_valid_header_name(name)
}

/// Checks whether a value is safe for the simple `name=value` cookie helper.
///
/// The helper rejects bytes at or below ASCII space, the delete character, semicolons,
/// and commas. These characters are excluded because this API assembles a compact
/// cookie pair and fixed attributes into one header value. This check is deliberately
/// narrow and is not a general-purpose parser or encoder for every cookie format.
///
/// Internal examples:
/// - `abc123` and `dark_mode` are accepted.
/// - Values containing a space, comma, semicolon, or control byte are rejected.
fn is_valid_cookie_value(value: &str) -> bool {
    !value
        .bytes()
        .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b';' || byte == b',')
}

// Serializes a response into the exact byte sequence written to a client socket.
//
// This private macro centralizes response framing so normal view responses, parser
// errors, and overload responses use the same wire format. Its arguments are the status
// value, a byte slice for the body, content type, application headers, whether to append
// the body, an optional connection directive, and an optional chunked-framing flag.
// Fixed bodies use Content-Length; streaming bodies use Transfer-Encoding: chunked.
// It appends every stored application header except Connection (which is managed by the
// server), writes the blank line that ends the header section, and appends fixed body
// bytes when requested.
//
// The body argument is treated as bytes from the start. This is important for binary
// responses: converting the body to text would corrupt arbitrary byte sequences.
// Header values are expected to have been validated before they reach this macro; the
// macro is a serializer, not a second validation layer.
//
// Conceptual examples:
// - A text response passes its body, content type, response headers, and `true`.
// - A HEAD response passes the represented body and headers with `false`.
// - A parser error passes its body, an empty header map, and `true`.
macro_rules! http_return {
    (
        $res_code:expr,
        $content:expr,
        $content_type:expr,
        $headers:expr,
        $include_body:expr
    ) => {
        http_return!(
            $res_code,
            $content,
            $content_type,
            $headers,
            $include_body,
            HTTP_CONNECTION_CLOSE,
            false
        )
    };
    (
        $res_code:expr,
        $content:expr,
        $content_type:expr,
        $headers:expr,
        $include_body:expr,
        $connection:expr
    ) => {
        http_return!(
            $res_code,
            $content,
            $content_type,
            $headers,
            $include_body,
            $connection,
            false
        )
    };
    (
        $res_code:expr,
        $content:expr,
        $content_type:expr,
        $headers:expr,
        $include_body:expr,
        $connection:expr,
        $chunked:expr
    ) => {{
        // Keep the body as bytes so binary responses remain intact.
        let content: &[u8] = $content;
        let include_body: bool = $include_body;
        let chunked: bool = $chunked;
        let framing_header = if chunked {
            "Transfer-Encoding: chunked\r\n".to_string()
        } else {
            format!("{}: {}\r\n", HTTP_RESPONSE_CONTENT_LENGTH, content.len())
        };

        // Make the response line and standard headers.
        let mut response = format!(
            "{} {}\r\n{}{}: {}\r\n{}: {}\r\n",
            HTTP_RESPONSE_VERSION,
            $res_code,
            framing_header,
            HTTP_RESPONSE_CONTENT_TYPE,
            $content_type,
            HTTP_RESPONSE_CONNECTION,
            $connection,
        )
        .into_bytes();

        // Add every stored header value.
        for (name, values) in ($headers).iter() {
            if name.eq_ignore_ascii_case(HTTP_RESPONSE_CONNECTION) {
                continue;
            }
            for value in values {
                response.extend_from_slice(format!("{}: {}\r\n", name, value).as_bytes());
            }
        }

        // Finish the headers and append the response body.
        response.extend_from_slice(HTTP_LINE_END);
        if include_body && !$res_code.starts_with("204 ") && !$res_code.starts_with("304 ") {
            response.extend_from_slice(content);
        }

        response
    }};
}

fn serialize_response(
    response: &BlankRes,
    is_head_request: bool,
    connection: &str,
) -> (Vec<u8>, Option<StreamBody>) {
    let stream = response.body.stream();
    let chunked = stream.is_some();
    let content = if chunked {
        &[][..]
    } else {
        response.body.content()
    };
    let bytes = http_return!(
        response.status,
        content,
        response.response_content_type(),
        &response.headers,
        !is_head_request && !chunked,
        connection,
        chunked
    );
    (bytes, if is_head_request { None } else { stream })
}

fn next_stream_chunk(stream: &StreamBody) -> Option<Vec<u8>> {
    loop {
        let chunk = stream.next_chunk()?;
        if !chunk.is_empty() {
            return Some(chunk);
        }
    }
}

fn write_chunked_stream_timeout(client: &mut TcpStream, stream: &StreamBody) -> io::Result<()> {
    while let Some(chunk) = next_stream_chunk(stream) {
        write_all_timeout(client, format!("{:x}\r\n", chunk.len()).as_bytes())?;
        write_all_timeout(client, &chunk)?;
        write_all_timeout(client, HTTP_LINE_END)?;
    }
    write_all_timeout(client, b"0\r\n\r\n")
}

#[cfg(target_os = "linux")]
async fn write_all_timeout_rt(
    client: &mut RuntimeTcpStream,
    timers: &TimerHandle,
    content: &[u8],
) -> io::Result<()> {
    match timers
        .timeout(
            client.write_all(content),
            Duration::from_millis(HTTP_WRITE_TIMEOUT_MS),
        )
        .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(TimeoutError::Elapsed) => Err(io::Error::from(io::ErrorKind::TimedOut)),
        Err(TimeoutError::Timer(_)) => Err(io::Error::other("runtime timer failed")),
    }
}

#[cfg(target_os = "linux")]
async fn write_chunked_stream_rt(
    client: &mut RuntimeTcpStream,
    timers: &TimerHandle,
    stream: &StreamBody,
) -> io::Result<()> {
    while let Some(chunk) = next_stream_chunk(stream) {
        write_all_timeout_rt(client, timers, format!("{:x}\r\n", chunk.len()).as_bytes()).await?;
        write_all_timeout_rt(client, timers, &chunk).await?;
        write_all_timeout_rt(client, timers, HTTP_LINE_END).await?;
    }
    write_all_timeout_rt(client, timers, b"0\r\n\r\n").await
}

/// A configurable HTTP server and route registry.
///
/// `Blank` stores the local bind host, TCP port, and a segment-trie route registry.
/// Route handlers are shared, thread-safe callables; [`BlankView`] remains available
/// as a function-pointer alias for compatibility. It is the main entry point for creating a server:
/// configure the bind address, register views, and then choose a blocking or
/// background-thread serving method.
///
/// Static path segments, `:parameter` segments, and `*catch-all` segments are supported.
/// Static segments take precedence over parameters, which take precedence over
/// catch-all segments. Query strings are parsed separately and are available through
/// [`BlankReq`].
/// [`Blank::route_func`] registers an any-method fallback. When method routes exist for a
/// path, a request with another supported method receives 405 and a sorted `Allow` header.
/// HEAD uses an explicit HEAD route when present, otherwise the GET route with its body
/// omitted.
///
/// The listener receives a snapshot of the router when the server starts. The
/// serving methods clone the current map into shared server state; later modifications
/// to the original `Blank` value do not update a running listener. Configure routes
/// before starting the server.
///
/// # Examples
///
/// A minimal route:
///
/// ```no_run
/// use blank_web::{Blank, BlankReq, BlankRes};
/// fn index(_request: &BlankReq, response: &mut BlankRes) {
///     response.text("Blank is running");
/// }
/// let mut app = Blank::new();
/// app.route_func("/", index);
/// app.serve().expect("server failed");
/// ```
///
/// Configure the address and multiple routes:
///
/// ```no_run
/// use blank_web::{Blank, BlankReq, BlankRes};
/// fn root(_: &BlankReq, out: &mut BlankRes) { out.text("root"); }
/// fn status(_: &BlankReq, out: &mut BlankRes) { out.json(r#"{"ready":true}"#); }
/// let mut app = Blank::new();
/// app.host("127.0.0.1").port(7600);
/// app.route_func("/", root).route_func("/status", status);
/// app.serve_await().expect("server failed");
/// ```
///
/// For an operating-system-selected port or background execution, use
/// [`Blank::serve_async`] and retain its [`BlankServer`] handle.
pub struct Blank {
    /// TCP Port on which the server listens on.
    tcp_port: Port,

    /// Host on which the server listens.
    ///
    /// localhost is the only available host right now by default.
    host: Host,

    /// Registered exact, parameter, and catch-all routes.
    router: Router,

    /// Application-wide state shared by all requests.
    state: Option<SharedState>,

    /// Global and route-group hooks copied into each running server snapshot.
    middleware: MiddlewareConfig,
}

/// A route-registration scope created by [`Blank::group`].
///
/// The group's prefix is applied to every registered route. Its before hooks execute
/// after global before hooks, and its after hooks execute before global after hooks.
///
/// # Examples
///
/// ```
/// use blank_web::{Blank, BlankReq, BlankRes};
/// fn users(_: &BlankReq, out: &mut BlankRes) { out.text("users"); }
/// let mut app = Blank::new();
/// app.group("/api", |group| {
///     group.get("/users", users);
/// });
/// assert!(app.has_route("/api/users"));
/// ```
pub struct BlankGroup<'a> {
    app: &'a mut Blank,
    prefix: String,
    before: Vec<BeforeHook>,
    after: Vec<AfterHook>,
}

impl Blank {
    /// Creates a server configuration with Blank's default host and port.
    ///
    /// The new value starts with the default port from the constants module, the
    /// default localhost host, and an empty route registry. Construction does not bind
    /// a socket or start a thread. Use [`Blank::host`], [`Blank::port`], and
    /// [`Blank::route_func`] to configure it before starting the listener.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::Blank;
    /// let app = Blank::new();
    /// assert_eq!(app.get_port(), 7600);
    /// ```
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn index(_: &BlankReq, out: &mut BlankRes) { out.text("hi"); }
    /// let mut app = Blank::new();
    /// app.route_func("/", index);
    /// assert!(app.has_route("/"));
    /// ```
    pub fn new() -> Self {
        Self {
            tcp_port: DEFAULT_PORT,
            host: LOCALHOST.to_string(),
            router: Router::default(),
            state: None,
            middleware: MiddlewareConfig::default(),
        }
    }

    /// Sets the application-wide typed state shared with request handlers.
    ///
    /// The value must be `Send + Sync + 'static` because connections are handled on
    /// worker threads. A later call replaces the previous state. Handlers retrieve it
    /// with [`BlankReq::state`].
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// app.state(String::from("service configuration"));
    /// ```
    pub fn state<T: Any + Send + Sync + 'static>(&mut self, state: T) -> &mut Self {
        self.state = Some(Arc::new(state));
        self
    }

    /// Mounts a directory at a URL prefix and serves regular files securely.
    ///
    /// Files are resolved beneath the canonicalized directory root. Absolute paths,
    /// parent segments, NUL bytes, and symlinks escaping the root are rejected. The
    /// response includes a guessed content type, ETag, Last-Modified, Accept-Ranges,
    /// If-None-Match, If-Modified-Since, and single-range `bytes=start-end` support.
    ///
    /// A directory request resolves `index.html`. Missing, inaccessible, or unsafe
    /// paths return `404 Not Found`; invalid ranges return `416 Range Not Satisfiable`.
    /// HEAD falls back to GET and strips the response body.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// app.static_dir("/assets", "./public");
    /// app.serve().unwrap();
    /// ```
    pub fn static_dir<P: AsRef<Path>>(&mut self, prefix: &str, root: P) -> &mut Self {
        let prefix = normalize_route(prefix);
        let root = fs::canonicalize(root.as_ref()).unwrap_or_else(|_| root.as_ref().to_path_buf());
        let exact = prefix.clone();
        let pattern = if prefix == "/" {
            "/*path".to_string()
        } else {
            format!("{prefix}/*path")
        };

        let exact_root = root.clone();
        self.get(&exact, move |request, response| {
            serve_static_request(request, response, &exact_root, "");
        });

        let pattern_root = root;
        self.get(&pattern, move |request, response| {
            let path = request.param("path").unwrap_or("");
            serve_static_request(request, response, &pattern_root, path);
        });
        self
    }

    /// Alias for [`Blank::static_dir`] with a plural name for directory mounts.
    pub fn static_files<P: AsRef<Path>>(&mut self, prefix: &str, root: P) -> &mut Self {
        self.static_dir(prefix, root)
    }

    /// Registers a global before hook.
    ///
    /// Hooks run in registration order for every valid request, including requests that
    /// become 404 or 405 responses. Return `true` to short-circuit route dispatch;
    /// return `false` to continue. After hooks still run after a short-circuit.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// let mut app = Blank::new();
    /// app.before(|_: &BlankReq, response: &mut BlankRes| {
    ///     response.set_header("X-Checked", "true");
    ///     false
    /// });
    /// ```
    pub fn before<F>(&mut self, hook: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) -> bool + Send + Sync + 'static,
    {
        self.middleware.before.push(Arc::new(hook));
        self
    }

    /// Registers a global after hook.
    ///
    /// Global after hooks run after route-group after hooks and execute for normal,
    /// short-circuited, 404, and 405 responses.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// let mut app = Blank::new();
    /// app.after(|_: &BlankReq, response: &mut BlankRes| {
    ///     response.set_header("X-Processed", "true");
    /// });
    /// ```
    pub fn after<F>(&mut self, hook: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.middleware.after.push(Arc::new(hook));
        self
    }

    /// Registers routes and hooks under a shared path prefix.
    ///
    /// The group's before hooks run after global before hooks; its after hooks run
    /// before global after hooks. Prefix matching is segment-based, so `/api` also
    /// scopes `/api/missing` but not `/apix`. Parameter segments are supported in the
    /// prefix. Group hooks run for 404 and 405 responses within the prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn users(_: &BlankReq, out: &mut BlankRes) { out.text("users"); }
    /// let mut app = Blank::new();
    /// app.group("/api", |group| {
    ///     group.get("/users", users);
    /// });
    /// assert!(app.has_route("/api/users"));
    /// ```
    pub fn group<F>(&mut self, prefix: &str, configure: F) -> &mut Self
    where
        F: FnOnce(&mut BlankGroup<'_>),
    {
        let mut group = BlankGroup {
            app: self,
            prefix: normalize_group_prefix(prefix),
            before: Vec::new(),
            after: Vec::new(),
        };
        configure(&mut group);
        let BlankGroup {
            app,
            prefix,
            before,
            after,
        } = group;
        app.middleware.groups.push(GroupMiddleware {
            prefix,
            before,
            after,
        });
        app
    }

    /// Sets the host or IP-address string used when the listener binds.
    ///
    /// The argument is converted into an owned `String` and replaces the currently
    /// configured host. This method only changes configuration; it does not resolve the
    /// host, check interface availability, or bind the socket. Binding occurs when
    /// `serve_await`, `serve`, or `serve_async` is called. Invalid or unavailable bind
    /// addresses are reported by those serving methods as a `BlankError`.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// app.host("127.0.0.1");
    /// assert_eq!(app.get_host(), "127.0.0.1");
    /// ```
    ///
    /// ```
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// app.host(String::from("localhost")).port(7600);
    /// ```
    pub fn host(&mut self, host: impl Into<String>) -> &mut Self {
        self.host = host.into();
        self
    }

    /// Returns the currently configured bind host.
    ///
    /// The result is a borrowed string slice from the `Blank` configuration. It reports
    /// the configured value, not necessarily the numeric address ultimately selected by
    /// the operating system. For the actual bound socket address, use
    /// [`BlankServer::local_addr`] on a server started with `serve_async`.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::Blank;
    /// let app = Blank::new();
    /// assert_eq!(app.get_host(), "localhost");
    /// ```
    ///
    /// ```
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// app.host("127.0.0.1");
    /// assert_eq!(app.get_host(), "127.0.0.1");
    /// ```
    pub fn get_host(&self) -> &str {
        &self.host
    }

    /// Sets the TCP port used when the listener binds.
    ///
    /// The value replaces the current configured port and is not bound immediately.
    /// Port `0` is permitted and asks the operating system to select an available port;
    /// inspect [`BlankServer::local_addr`] to discover that selected port when using
    /// `serve_async`. A bind failure is returned by the serving method rather than by
    /// this configuration setter.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// app.port(8080);
    /// assert_eq!(app.get_port(), 8080);
    /// ```
    ///
    /// ```
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// app.port(0); // Ask the operating system to choose the port at bind time.
    /// ```
    pub fn port(&mut self, port: Port) -> &mut Self {
        self.tcp_port = port;
        self
    }

    /// Returns the currently configured TCP port.
    ///
    /// This is the requested port stored in the configuration. When the configured
    /// value is `0`, this accessor continues to return `0`; it does not report the
    /// ephemeral port chosen after binding. Use [`BlankServer::local_addr`] for the
    /// actual listening address returned by the operating system.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// app.port(5748);
    /// assert_eq!(app.get_port(), 5748);
    /// ```
    ///
    /// ```
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// app.port(0);
    /// assert_eq!(app.get_port(), 0);
    /// ```
    pub fn get_port(&self) -> Port {
        self.tcp_port
    }

    /// Registers an any-method fallback view for a path pattern.
    ///
    /// If `route` does not begin with `/`, a leading slash is added before the entry is
    /// stored. No other normalization is performed: paths are not made lowercase, and
    /// trailing slashes are not removed. A segment beginning with `:` captures one
    /// path component, while a final segment beginning with `*` captures the remaining
    /// path. Static segments take precedence over parameters, which take precedence over
    /// catch-all segments. Query strings are excluded from the route pattern and can be
    /// read from the request's query accessors.
    ///
    /// The fallback is used for any method that does not have a method-specific
    /// registration for the same path pattern. Registering the same normalized path
    /// pattern again replaces the previous function. The method returns `&mut Self` to
    /// allow chained registrations. A running server uses the router snapshot taken when it started,
    /// so register or replace routes before invoking a serving method.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn home(_: &BlankReq, out: &mut BlankRes) { out.text("home"); }
    /// let mut app = Blank::new();
    /// app.route_func("/", home);
    /// assert!(app.has_route("/"));
    /// ```
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn first(_: &BlankReq, out: &mut BlankRes) { out.text("first"); }
    /// fn replacement(_: &BlankReq, out: &mut BlankRes) { out.text("replacement"); }
    /// let mut app = Blank::new();
    /// app.route_func("health", first); // Stored as "/health".
    /// app.route_func("/health", replacement); // Replaces the existing view.
    /// assert_eq!(app.route_count(), 1);
    /// ```
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn user(_: &BlankReq, out: &mut BlankRes) { out.text("user"); }
    /// let mut app = Blank::new();
    /// app.route_func("/users/:id", user);
    /// app.route_func("/static/*path", user);
    /// assert_eq!(app.route_count(), 2);
    /// ```
    pub fn route_func<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.router.add_any(&normalize_route(route), Arc::new(view));
        self
    }

    /// Registers an asynchronous any-method handler.
    ///
    /// The handler takes owned request and response values and returns a future that
    /// produces the response. This supports ordinary `async fn` items and capturing
    /// async closures. Async routes run only with [`Blank::serve_rt`]; the legacy
    /// blocking server responds with 501 for them.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    ///
    /// async fn index(_: BlankReq, mut response: BlankRes) -> BlankRes {
    ///     response.text("async index");
    ///     response
    /// }
    ///
    /// let mut app = Blank::new();
    /// app.route_async("/", index);
    /// assert!(app.has_route("/"));
    /// ```
    pub fn route_async<F, Fut>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(BlankReq, BlankRes) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = BlankRes> + Send + 'static,
    {
        self.router
            .add_async_any(&normalize_route(route), async_handler(view));
        self
    }

    /// Registers an asynchronous handler for a specific HTTP method.
    ///
    /// The method is normalized to uppercase. Method-specific handlers retain the
    /// router's normal precedence and 405/`Allow` behavior. Use [`Blank::serve_rt`] to
    /// execute async routes; the legacy blocking server responds with 501 for them.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    ///
    /// async fn list(_: BlankReq, mut response: BlankRes) -> BlankRes {
    ///     response.json("[]");
    ///     response
    /// }
    ///
    /// let mut app = Blank::new();
    /// app.route_method_async("/items", "get", list);
    /// assert!(app.has_route("/items"));
    /// ```
    pub fn route_method_async<F, Fut>(&mut self, route: &str, method: &str, view: F) -> &mut Self
    where
        F: Fn(BlankReq, BlankRes) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = BlankRes> + Send + 'static,
    {
        self.router.add_async_method(
            &normalize_route(route),
            &method.to_ascii_uppercase(),
            async_handler(view),
        );
        self
    }

    fn route_method<F>(&mut self, route: &str, method: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.router
            .add_method(&normalize_route(route), method, Arc::new(view));
        self
    }

    /// Registers a handler for GET requests to a path pattern.
    ///
    /// A matching GET route takes precedence over an any-method [`Blank::route_func`]
    /// fallback. A GET route also serves HEAD requests when no explicit HEAD handler
    /// is registered; the HEAD response body is omitted.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn index(_: &BlankReq, out: &mut BlankRes) { out.text("index"); }
    /// let mut app = Blank::new();
    /// app.get("/", index);
    /// assert!(app.has_route("/"));
    /// ```
    pub fn get<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.route_method(route, HTTP_METHOD_GET, view)
    }

    /// Registers a handler for POST requests to a path pattern.
    ///
    /// A matching POST route takes precedence over an any-method
    /// [`Blank::route_func`] fallback.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn create(_: &BlankReq, out: &mut BlankRes) { out.created(); }
    /// let mut app = Blank::new();
    /// app.post("/items", create);
    /// assert!(app.has_route("/items"));
    /// ```
    pub fn post<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.route_method(route, HTTP_METHOD_POST, view)
    }

    /// Registers a handler for PUT requests to a path pattern.
    ///
    /// A matching PUT route takes precedence over an any-method
    /// [`Blank::route_func`] fallback.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn replace(_: &BlankReq, out: &mut BlankRes) { out.text("replaced"); }
    /// let mut app = Blank::new();
    /// app.put("/items/1", replace);
    /// assert!(app.has_route("/items/1"));
    /// ```
    pub fn put<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.route_method(route, HTTP_METHOD_PUT, view)
    }

    /// Registers a handler for PATCH requests to a path pattern.
    ///
    /// A matching PATCH route takes precedence over an any-method
    /// [`Blank::route_func`] fallback.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn update(_: &BlankReq, out: &mut BlankRes) { out.text("updated"); }
    /// let mut app = Blank::new();
    /// app.patch("/items/1", update);
    /// assert!(app.has_route("/items/1"));
    /// ```
    pub fn patch<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.route_method(route, HTTP_METHOD_PATCH, view)
    }

    /// Registers a handler for DELETE requests to a path pattern.
    ///
    /// A matching DELETE route takes precedence over an any-method
    /// [`Blank::route_func`] fallback.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn remove(_: &BlankReq, out: &mut BlankRes) { out.no_content(); }
    /// let mut app = Blank::new();
    /// app.delete("/items/1", remove);
    /// assert!(app.has_route("/items/1"));
    /// ```
    pub fn delete<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.route_method(route, HTTP_METHOD_DELETE, view)
    }

    /// Registers a handler for HEAD requests to a path pattern.
    ///
    /// An explicit HEAD handler takes precedence over the fallback to a GET handler.
    /// Regardless of the selected handler, the serialized response body is omitted.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn metadata(_: &BlankReq, out: &mut BlankRes) { out.header("X-Resource", "item"); }
    /// let mut app = Blank::new();
    /// app.head("/items", metadata);
    /// assert!(app.has_route("/items"));
    /// ```
    pub fn head<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.route_method(route, HTTP_METHOD_HEAD, view)
    }

    /// Registers a handler for OPTIONS requests to a path pattern.
    ///
    /// A matching OPTIONS route takes precedence over an any-method
    /// [`Blank::route_func`] fallback.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn options(_: &BlankReq, out: &mut BlankRes) { out.header("Allow", "GET, HEAD"); }
    /// let mut app = Blank::new();
    /// app.options("/items", options);
    /// assert!(app.has_route("/items"));
    /// ```
    pub fn options<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.route_method(route, HTTP_METHOD_OPTIONS, view)
    }

    /// Checks whether the normalized route key is present in the registry.
    ///
    /// The supplied pattern is passed through the same leading-slash normalization
    /// used by every route builder, so checking `health` finds a route registered as
    /// `/health`. Parameter and catch-all names must match their registered pattern.
    /// This method examines the configuration held by this `Blank` value; it does not
    /// inspect a separately running server's already-cloned router snapshot.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn health(_: &BlankReq, out: &mut BlankRes) { out.text("ok"); }
    /// let mut app = Blank::new();
    /// app.route_func("/health", health);
    /// assert!(app.has_route("health"));
    /// ```
    ///
    /// ```
    /// use blank_web::Blank;
    /// let app = Blank::new();
    /// assert!(!app.has_route("/missing"));
    /// ```
    pub fn has_route(&self, route: &str) -> bool {
        self.router.has_path(&normalize_route(route))
    }

    /// Removes the route associated with the normalized path.
    ///
    /// The same leading-slash normalization used during registration is applied before
    /// removal. Every method-specific and any-method registration for the path pattern
    /// is removed. The return value is `true` when at least one entry existed, or `false`
    /// when no matching entry was present. This affects the configuration in this
    /// `Blank` value; it does not rewrite the route snapshot of a server that has
    /// already started.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn home(_: &BlankReq, out: &mut BlankRes) { out.text("home"); }
    /// let mut app = Blank::new();
    /// app.route_func("/", home);
    /// assert!(app.remove_route("/"));
    /// assert!(!app.has_route("/"));
    /// ```
    ///
    /// ```
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// assert!(!app.remove_route("unknown"));
    /// ```
    pub fn remove_route(&mut self, route: &str) -> bool {
        self.router.remove_path(&normalize_route(route))
    }

    /// Removes every route from this server configuration.
    ///
    /// After this method returns, the route registry is empty and `route_count()` is
    /// zero. It returns the mutable configuration so new routes can be registered in
    /// the same chain. As with other registry changes, clearing routes does not affect a
    /// listener that has already taken its startup snapshot.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn home(_: &BlankReq, out: &mut BlankRes) { out.text("home"); }
    /// let mut app = Blank::new();
    /// app.route_func("/", home).clear_routes();
    /// assert_eq!(app.route_count(), 0);
    /// ```
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn status(_: &BlankReq, out: &mut BlankRes) { out.text("ok"); }
    /// let mut app = Blank::new();
    /// app.clear_routes().route_func("/status", status);
    /// assert_eq!(app.route_count(), 1);
    /// ```
    pub fn clear_routes(&mut self) -> &mut Self {
        self.router.clear();
        self
    }

    /// Returns the number of currently registered route keys.
    ///
    /// The count reflects registered any-method and method-specific handlers. Registering
    /// a duplicate normalized path/method key replaces its view and does not increase the
    /// count. This method does not count active connections, workers, or routes in a
    /// server snapshot that was started earlier.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn page(_: &BlankReq, out: &mut BlankRes) { out.text("page"); }
    /// let mut app = Blank::new();
    /// assert_eq!(app.route_count(), 0);
    /// app.route_func("/page", page);
    /// assert_eq!(app.route_count(), 1);
    /// ```
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn page(_: &BlankReq, out: &mut BlankRes) { out.text("page"); }
    /// let mut app = Blank::new();
    /// app.route_func("page", page).route_func("/page", page);
    /// assert_eq!(app.route_count(), 1);
    /// ```
    pub fn route_count(&self) -> usize {
        self.router.route_count()
    }

    /// Binds the configured address and runs the listener on the current thread.
    ///
    /// This is Blank's blocking serving entry point. It first attempts to bind a TCP
    /// listener to the configured host and port, then enters the accept loop. The call
    /// does not return while the server is operating normally; it returns if the
    /// listener encounters an accept error. Unlike `serve_async`, this entry point does
    /// not return a handle through which the caller can request shutdown. Errors from
    /// binding or accepting are represented by `BlankError`.
    ///
    /// The listener uses blocking operating-system socket operations. It does not busy
    /// poll an idle socket. Each accepted connection is assigned to a bounded worker
    /// thread, and the router is cloned when serving begins. This method is useful
    /// when the server should own the main thread. Use [`Blank::serve_async`] when the
    /// caller needs the server to run on a background thread and wants a stop handle.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn index(_: &BlankReq, out: &mut BlankRes) { out.text("hello"); }
    /// let mut app = Blank::new();
    /// app.route_func("/", index);
    /// app.serve_await().expect("server failed");
    /// ```
    ///
    /// ```no_run
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn health(_: &BlankReq, out: &mut BlankRes) { out.text("ok"); }
    /// let mut app = Blank::new();
    /// app.host("127.0.0.1").port(9000).route_func("/health", health);
    /// app.serve().expect("server failed");
    /// ```
    pub fn serve_await(&self) -> Result<(), BlankError> {
        let server = bind_server(&self.host, self.tcp_port)?;
        run_server(
            server,
            Arc::new(self.router.clone()),
            self.state.clone(),
            Arc::new(self.middleware.clone()),
            Arc::new(AtomicBool::new(false)),
        )
    }

    /// Runs the server with the same blocking behavior as [`Blank::serve_await`].
    ///
    /// `serve` is an alias rather than a separate execution mode. It binds the
    /// configured host and port, clones the current router for the listener, and
    /// blocks the calling thread in the server loop. The result reports the same
    /// `BlankError` failures as `serve_await`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn index(_: &BlankReq, out: &mut BlankRes) { out.text("hello"); }
    /// let mut app = Blank::new();
    /// app.route_func("/", index);
    /// app.serve().expect("server failed");
    /// ```
    ///
    /// ```no_run
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn api(_: &BlankReq, out: &mut BlankRes) { out.json(r#"{"ready":true}"#); }
    /// let mut app = Blank::new();
    /// app.port(7601).route_func("/ready", api);
    /// app.serve().expect("server failed");
    /// ```
    pub fn serve(&self) -> Result<(), BlankError> {
        self.serve_await()
    }

    /// Runs the server using Blank's asynchronous runtime and nonblocking sockets.
    ///
    /// This mode binds an asynchronous TCP listener, polls connections through the
    /// runtime reactor, and dispatches each request as a runtime task. Async handlers
    /// registered with [`Blank::route_async`] and [`Blank::route_method_async`] are
    /// awaited directly. Synchronous handlers also run on runtime workers; keep them
    /// short and use an async handler with `spawn_blocking` for long blocking work.
    ///
    /// The call blocks while the server is running, like [`Blank::serve`]. It returns
    /// when the accept loop fails. The current runtime socket backend is Linux-only;
    /// other platforms return [`crate::constants::ERROR_RUNTIME_UNSUPPORTED`]. The existing blocking
    /// `serve` and `serve_await` methods remain unchanged.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use blank_web::{Blank, BlankReq, BlankRes};
    ///
    /// async fn home(_: BlankReq, mut response: BlankRes) -> BlankRes {
    ///     response.text("served by Blank's runtime");
    ///     response
    /// }
    ///
    /// let mut app = Blank::new();
    /// app.route_method_async("/", "GET", home);
    /// app.serve_rt().expect("runtime server failed");
    /// ```
    #[cfg(target_os = "linux")]
    pub fn serve_rt(&self) -> Result<(), BlankError> {
        let worker_count = thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1);
        let executor = Executor::new(worker_count).map_err(|_| ERROR_SPAWN_SERVER_THREAD)?;
        let mut listener = executor
            .tcp_listener((self.host.as_str(), self.tcp_port))
            .map_err(|_| ERROR_BIND_SERVER)?;
        let routes = Arc::new(self.router.clone());
        let state = self.state.clone();
        let middleware = Arc::new(self.middleware.clone());
        let active = Arc::new(AtomicUsize::new(0));
        let timers = executor.timer_handle();
        let executor_ref = &executor;

        executor.block_on(async move {
            loop {
                let (mut client, _) = listener
                    .accept()
                    .await
                    .map_err(|_| ERROR_ACCEPT_CONNECTION)?;

                if active.fetch_add(1, Ordering::AcqRel) >= MAX_ACTIVE_CONNECTIONS {
                    active.fetch_sub(1, Ordering::AcqRel);
                    let response = http_return!(
                        HTTP_SERVICE_UNAVAILABLE,
                        BODY_SERVICE_UNAVAILABLE.as_bytes(),
                        CONTENT_TYPE_TEXT,
                        &HashMap::<String, Vec<String>>::new(),
                        true
                    );
                    let write = client.write_all(&response);
                    let _ = timers
                        .timeout(write, Duration::from_millis(HTTP_WRITE_TIMEOUT_MS))
                        .await;
                    continue;
                }

                let connection = ActiveConnection(Arc::clone(&active));
                let task = handle_connection_rt(
                    client,
                    Arc::clone(&routes),
                    state.clone(),
                    Arc::clone(&middleware),
                    timers.clone(),
                    connection,
                );
                drop(executor_ref.spawn(task));
            }
        })
    }

    /// Returns [`crate::constants::ERROR_RUNTIME_UNSUPPORTED`] where no runtime socket reactor exists.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, constants::ERROR_RUNTIME_UNSUPPORTED};
    /// let app = Blank::new();
    /// assert_eq!(app.serve_rt(), Err(ERROR_RUNTIME_UNSUPPORTED));
    /// ```
    #[cfg(not(target_os = "linux"))]
    pub fn serve_rt(&self) -> Result<(), BlankError> {
        Err(ERROR_RUNTIME_UNSUPPORTED)
    }

    /// Binds the configured address and starts the listener on a background OS thread.
    ///
    /// Despite the method name, this implementation does not return a Future and does
    /// not use an async runtime. It creates a named operating-system thread to run the
    /// same blocking listener loop used by `serve_await`. The method itself returns
    /// after the listener has been bound and the thread has been spawned, yielding a
    /// [`BlankServer`] handle that exposes the actual local address and controls
    /// shutdown.
    ///
    /// The route registry is cloned before the new thread starts. Register or remove
    /// routes before this call; later edits to the original `Blank` configuration do
    /// not update the server that is already running. Binding and thread-spawn failures
    /// are returned as `BlankError`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn health(_: &BlankReq, out: &mut BlankRes) { out.text("healthy"); }
    /// let mut app = Blank::new();
    /// app.port(0).route_func("/health", health);
    /// let server = app.serve_async().expect("could not start");
    /// println!("bound at {}", server.local_addr());
    /// server.async_stop().expect("could not stop");
    /// ```
    ///
    /// ```no_run
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn index(_: &BlankReq, out: &mut BlankRes) { out.text("background server"); }
    /// let mut app = Blank::new();
    /// app.route_func("/", index);
    /// let server = app.serve_async().expect("could not start");
    /// // Other application work can run here while the listener uses its own thread.
    /// server.async_stop().expect("could not stop");
    /// ```
    pub fn serve_async(&self) -> Result<BlankServer, BlankError> {
        let server = bind_server(&self.host, self.tcp_port)?;
        let address = server.local_addr().map_err(|_| ERROR_BIND_SERVER)?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let routes = Arc::new(self.router.clone());
        let state = self.state.clone();
        let middleware = Arc::new(self.middleware.clone());

        let handle = thread::Builder::new()
            .name(SERVER_THREAD_NAME.to_string())
            .spawn(move || run_server(server, routes, state, middleware, thread_stop))
            .map_err(|_| ERROR_SPAWN_SERVER_THREAD)?;

        Ok(BlankServer {
            stop,
            address,
            thread: Some(handle),
        })
    }
}

impl BlankGroup<'_> {
    /// Registers a before hook scoped to this route group.
    ///
    /// Return `true` to short-circuit route dispatch. Group hooks run after global
    /// before hooks and also apply to 404 and 405 responses under the group's prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// let mut app = Blank::new();
    /// app.group("/api", |group| {
    ///     group.before(|_: &BlankReq, _: &mut BlankRes| false);
    /// });
    /// ```
    pub fn before<F>(&mut self, hook: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) -> bool + Send + Sync + 'static,
    {
        self.before.push(Arc::new(hook));
        self
    }

    /// Registers an after hook scoped to this route group.
    ///
    /// Group after hooks run in reverse group nesting order before global after hooks.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// let mut app = Blank::new();
    /// app.group("/api", |group| {
    ///     group.after(|_: &BlankReq, _: &mut BlankRes| {});
    /// });
    /// ```
    pub fn after<F>(&mut self, hook: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        self.after.push(Arc::new(hook));
        self
    }

    /// Registers an any-method fallback route under the group prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn handler(_: &BlankReq, out: &mut BlankRes) { out.text("ok"); }
    /// let mut app = Blank::new();
    /// app.group("/api", |group| { group.route_func("/health", handler); });
    /// assert!(app.has_route("/api/health"));
    /// ```
    pub fn route_func<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        let route = join_group_route(&self.prefix, route);
        self.app.route_func(&route, view);
        self
    }

    /// Registers an asynchronous any-method handler under the group prefix.
    ///
    /// The handler takes owned request and response values and returns a response.
    /// Async handlers require [`Blank::serve_rt`].
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    ///
    /// async fn health(_: BlankReq, mut response: BlankRes) -> BlankRes {
    ///     response.text("ok");
    ///     response
    /// }
    ///
    /// let mut app = Blank::new();
    /// app.group("/api", |group| { group.route_async("/health", health); });
    /// assert!(app.has_route("/api/health"));
    /// ```
    pub fn route_async<F, Fut>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(BlankReq, BlankRes) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = BlankRes> + Send + 'static,
    {
        let route = join_group_route(&self.prefix, route);
        self.app.route_async(&route, view);
        self
    }

    /// Registers an asynchronous method-specific handler under the group prefix.
    ///
    /// The method is normalized to uppercase. Async handlers require
    /// [`Blank::serve_rt`].
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    ///
    /// async fn create(_: BlankReq, mut response: BlankRes) -> BlankRes {
    ///     response.created();
    ///     response
    /// }
    ///
    /// let mut app = Blank::new();
    /// app.group("/api", |group| {
    ///     group.route_method_async("/items", "POST", create);
    /// });
    /// assert!(app.has_route("/api/items"));
    /// ```
    pub fn route_method_async<F, Fut>(&mut self, route: &str, method: &str, view: F) -> &mut Self
    where
        F: Fn(BlankReq, BlankRes) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = BlankRes> + Send + 'static,
    {
        let route = join_group_route(&self.prefix, route);
        self.app.route_method_async(&route, method, view);
        self
    }

    /// Registers a GET handler under the group prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn handler(_: &BlankReq, out: &mut BlankRes) { out.text("ok"); }
    /// let mut app = Blank::new();
    /// app.group("/api", |group| { group.get("/health", handler); });
    /// assert!(app.has_route("/api/health"));
    /// ```
    pub fn get<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        let route = join_group_route(&self.prefix, route);
        self.app.get(&route, view);
        self
    }

    /// Registers a POST handler under the group prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn handler(_: &BlankReq, out: &mut BlankRes) { out.created(); }
    /// let mut app = Blank::new();
    /// app.group("/api", |group| { group.post("/items", handler); });
    /// assert!(app.has_route("/api/items"));
    /// ```
    pub fn post<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        let route = join_group_route(&self.prefix, route);
        self.app.post(&route, view);
        self
    }

    /// Registers a PUT handler under the group prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn handler(_: &BlankReq, out: &mut BlankRes) { out.text("updated"); }
    /// let mut app = Blank::new();
    /// app.group("/api", |group| { group.put("/items", handler); });
    /// assert!(app.has_route("/api/items"));
    /// ```
    pub fn put<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        let route = join_group_route(&self.prefix, route);
        self.app.put(&route, view);
        self
    }

    /// Registers a PATCH handler under the group prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn handler(_: &BlankReq, out: &mut BlankRes) { out.text("patched"); }
    /// let mut app = Blank::new();
    /// app.group("/api", |group| { group.patch("/items", handler); });
    /// assert!(app.has_route("/api/items"));
    /// ```
    pub fn patch<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        let route = join_group_route(&self.prefix, route);
        self.app.patch(&route, view);
        self
    }

    /// Registers a DELETE handler under the group prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn handler(_: &BlankReq, out: &mut BlankRes) { out.no_content(); }
    /// let mut app = Blank::new();
    /// app.group("/api", |group| { group.delete("/items", handler); });
    /// assert!(app.has_route("/api/items"));
    /// ```
    pub fn delete<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        let route = join_group_route(&self.prefix, route);
        self.app.delete(&route, view);
        self
    }

    /// Registers a HEAD handler under the group prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn handler(_: &BlankReq, out: &mut BlankRes) { out.header("X-Item", "yes"); }
    /// let mut app = Blank::new();
    /// app.group("/api", |group| { group.head("/items", handler); });
    /// assert!(app.has_route("/api/items"));
    /// ```
    pub fn head<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        let route = join_group_route(&self.prefix, route);
        self.app.head(&route, view);
        self
    }

    /// Registers an OPTIONS handler under the group prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use blank_web::{Blank, BlankReq, BlankRes};
    /// fn handler(_: &BlankReq, out: &mut BlankRes) { out.header("Allow", "GET"); }
    /// let mut app = Blank::new();
    /// app.group("/api", |group| { group.options("/items", handler); });
    /// assert!(app.has_route("/api/items"));
    /// ```
    pub fn options<F>(&mut self, route: &str, view: F) -> &mut Self
    where
        F: Fn(&BlankReq, &mut BlankRes) + Send + Sync + 'static,
    {
        let route = join_group_route(&self.prefix, route);
        self.app.options(&route, view);
        self
    }
}

/// Owns the lifecycle handle for a server started by [`Blank::serve_async`].
///
/// The handle stores a shared stop flag, the bound local socket address, and the join
/// handle for the listener thread. It is intentionally owned: calling `async_stop`
/// consumes the handle, signals shutdown, wakes the blocking listener, and waits for
/// the listener thread to finish. Dropping the handle performs the same shutdown path
/// automatically, so a server is not left running solely because its handle went out
/// of scope.
///
/// Shutdown stops accepting new connections. Request workers that have already been
/// started are joined before the listener thread exits. Their socket reads and writes
/// have deadlines, but application view functions are ordinary synchronous functions;
/// a view that blocks indefinitely can therefore delay shutdown. The handle does not
/// expose a non-blocking stop operation or a restart operation.
///
/// # Examples
///
/// ```no_run
/// use blank_web::{Blank, BlankReq, BlankRes};
/// fn index(_: &BlankReq, out: &mut BlankRes) { out.text("hi"); }
/// let mut app = Blank::new();
/// app.port(0).route_func("/", index);
/// let server = app.serve_async().expect("start failed");
/// println!("address: {}", server.local_addr());
/// server.async_stop().expect("stop failed");
/// ```
///
/// Dropping the handle also stops the background listener:
///
/// ```no_run
/// use blank_web::Blank;
/// let app = Blank::new();
/// let server = app.serve_async().expect("start failed");
/// drop(server); // Drop requests shutdown and joins the server thread.
/// ```
pub struct BlankServer {
    /// Shared shutdown signal observed by the listener thread. Shutdown sets this flag
    /// before opening the local wake-up connection that releases blocking `accept()`.
    stop: Arc<AtomicBool>,
    /// Actual socket address returned by the operating system after binding, including
    /// an ephemeral port when the configured port was zero.
    address: SocketAddr,
    /// Listener thread join handle. Taking this option during shutdown prevents the
    /// same thread from being joined more than once.
    thread: Option<JoinHandle<Result<(), BlankError>>>,
}

impl BlankServer {
    /// Returns the actual local socket address selected when the listener was bound.
    ///
    /// This value comes from `TcpListener::local_addr`, so it is more authoritative than
    /// the configured host and port when the port was set to `0`. The returned address
    /// is a copy and can be inspected after the listener starts. It does not indicate
    /// whether the server is still running; use the handle's ownership and shutdown
    /// methods to control its lifecycle.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use blank_web::Blank;
    /// let app = Blank::new();
    /// let server = app.serve_async().expect("bind failed");
    /// let address = server.local_addr();
    /// println!("{}:{}", address.ip(), address.port());
    /// server.async_stop().expect("stop failed");
    /// ```
    ///
    /// ```no_run
    /// use blank_web::Blank;
    /// let mut app = Blank::new();
    /// app.port(0);
    /// let server = app.serve_async().expect("bind failed");
    /// assert_ne!(server.local_addr().port(), 0);
    /// server.async_stop().expect("stop failed");
    /// ```
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// Stops the listener thread and waits for server shutdown to complete.
    ///
    /// The method consumes the handle, sets the shared stop flag, creates a local
    /// connection to wake the listener if it is blocked in `accept()`, and joins the
    /// listener thread. The listener then joins workers that were already servicing
    /// accepted connections. A successful join returns the listener loop's result, so
    /// an accept-loop error can be returned as `BlankError`; a thread panic is mapped to
    /// the configured server-thread-panic error.
    ///
    /// Because the handle is consumed, it cannot be used again after this call. The
    /// same stop-and-join operation is used by `Drop`, so explicit shutdown is optional
    /// when scope-based shutdown is sufficient.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use blank_web::Blank;
    /// let app = Blank::new();
    /// let server = app.serve_async().expect("start failed");
    /// server.async_stop().expect("shutdown failed");
    /// ```
    ///
    /// ```no_run
    /// use blank_web::Blank;
    /// let app = Blank::new();
    /// let server = app.serve_async().expect("start failed");
    /// let address = server.local_addr();
    /// println!("server at {address}");
    /// let shutdown_result = server.async_stop();
    /// assert!(shutdown_result.is_ok());
    /// ```
    pub fn async_stop(mut self) -> Result<(), BlankError> {
        self.stop_and_join()
    }

    /// Performs the shared shutdown procedure used by explicit stop and `Drop`.
    ///
    /// Taking the optional join handle makes shutdown idempotent for the lifetime of the
    /// handle: after it has been taken, a later call returns `Ok(())` without signaling
    /// or joining a second time. On the first call, the method stores `true` in the
    /// shared stop flag with release ordering, makes a short local TCP connection to
    /// wake the listener's blocking `accept`, and joins the listener thread.
    ///
    /// The wake-up connection is not an application request. The listener checks the
    /// stop flag immediately after accepting it and closes that connection instead of
    /// dispatching it to a worker. The join waits for the listener loop and its active
    /// workers to finish. A panic in the listener thread is translated into the
    /// configured server-thread-panic error.
    fn stop_and_join(&mut self) -> Result<(), BlankError> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };

        self.stop.store(true, Ordering::Release);

        // A local connection wakes the listener without polling or sleeping.
        let wake_address = loopback_address(self.address);
        let _ = TcpStream::connect_timeout(
            &wake_address,
            Duration::from_millis(SERVER_WAKE_TIMEOUT_MS),
        );

        thread.join().map_err(|_| ERROR_SERVER_THREAD_PANIC)?
    }
}

/// Ensures that dropping a server handle also stops and joins its listener thread.
///
/// This prevents the background listener from silently outliving the value that owns
/// its lifecycle. `Drop` calls the same internal shutdown routine as `async_stop`, but
/// cannot return an error; any shutdown error is therefore intentionally ignored at
/// drop time. Applications that need to observe a thread-panic error should call
/// `async_stop` explicitly before the handle is dropped.
///
/// # Examples
///
/// ```no_run
/// use blank_web::Blank;
/// let app = Blank::new();
/// let server = app.serve_async().expect("start failed");
/// drop(server); // The listener is stopped and joined here.
/// ```
///
/// ```no_run
/// use blank_web::Blank;
/// let app = Blank::new();
/// {
///     let _server = app.serve_async().expect("start failed");
/// } // The handle leaves scope, triggering shutdown.
/// ```
impl Drop for BlankServer {
    /// Runs the shutdown procedure when the owning handle leaves scope.
    ///
    /// Drop cannot return the result of joining the listener thread, so this method
    /// deliberately discards the internal shutdown result. Call `async_stop` explicitly
    /// when the caller needs to observe a shutdown error.
    fn drop(&mut self) {
        // Do not leave a server thread running when its handle is dropped.
        let _ = self.stop_and_join();
    }
}

/// Creates the TCP listener for a configured host and port.
///
/// The host string and numeric port are combined into the address string passed to
/// `TcpListener::bind`. Any operating-system bind error is mapped to Blank's bind
/// error constant, keeping the public error type independent of the full `io::Error`.
/// This function does not start accepting connections; it only returns the bound
/// listener. Both blocking and background serving paths use it before starting the
/// listener loop.
///
/// Internal examples:
/// - Binding `127.0.0.1` with a fixed port creates a listener on that local endpoint if available.
/// - Binding with port `0` lets the operating system select a free port, discoverable through `local_addr()`.
fn bind_server(host: &str, port: Port) -> Result<TcpListener, BlankError> {
    TcpListener::bind(format!("{}:{}", host, port)).map_err(|_| ERROR_BIND_SERVER)
}

/// Produces a loopback destination with the same port for listener wake-up.
///
/// During shutdown, the listener may be blocked inside `accept()`. Connecting to the
/// listener's own port creates a connection that releases that blocking call. If the
/// bound address is an unspecified IPv4 or IPv6 address, this helper substitutes the
/// corresponding loopback address because an unspecified address is a bind wildcard,
/// not the destination needed for the local wake-up connection. A concrete bound IP is
/// preserved unchanged.
///
/// Internal examples:
/// - An unspecified IPv4 listener becomes `127.0.0.1:<same-port>`.
/// - An unspecified IPv6 listener becomes `[::1]:<same-port>`.
/// - A concrete loopback or interface address is returned unchanged.
fn loopback_address(address: SocketAddr) -> SocketAddr {
    match address {
        SocketAddr::V4(address) if address.ip().is_unspecified() => {
            SocketAddr::from(([127, 0, 0, 1], address.port()))
        }
        SocketAddr::V6(address) if address.ip().is_unspecified() => {
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], address.port()))
        }
        address => address,
    }
}

/// Runs the blocking accept loop and dispatches connections to a bounded worker set.
///
/// The listener thread waits in `accept()` until a client connects or the shutdown
/// wake-up connection arrives. Interrupted accepts are retried; other accept errors
/// terminate the loop with Blank's accept error. After each accepted connection, the
/// stop flag is checked before the client can become application work. Completed
/// worker handles are reaped before the maximum-active-connection limit is evaluated.
///
/// When the active worker count has reached the configured maximum, the newly accepted
/// client receives a short `503 Service Unavailable` response and is closed. Otherwise,
/// a named worker thread is spawned to run `handle_connection`. If spawning a worker
/// fails, that client is not dispatched and the loop continues. On exit, the listener
/// joins every worker still recorded in the list before returning its final result.
///
/// The shared router is immutable while workers use it. The `Arc` lets each worker
/// own a reference without copying the full map for every lookup.
fn run_server(
    server: TcpListener,
    routes: Arc<Router>,
    state: Option<SharedState>,
    middleware: Arc<MiddlewareConfig>,
    stop: Arc<AtomicBool>,
) -> Result<(), BlankError> {
    // Keep worker handles so completed workers can be reaped and shutdown is clean.
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    let mut result = Ok(());

    loop {
        // The listener blocks here until a client connects or shutdown wakes it.
        let (client, _address) = match server.accept() {
            Ok(connection) => connection,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                result = Err(ERROR_ACCEPT_CONNECTION);
                break;
            }
        };

        // The wake connection exists only to release accept() during shutdown.
        if stop.load(Ordering::Acquire) {
            let _ = client.shutdown(Shutdown::Both);
            break;
        }

        // Remove completed workers before checking the connection limit.
        reap_workers(&mut workers);

        // Refuse excess connections instead of creating an unbounded number of threads.
        if workers.len() >= MAX_ACTIVE_CONNECTIONS {
            write_service_unavailable(client);
            continue;
        }

        let routes = Arc::clone(&routes);
        let state = state.clone();
        let middleware = Arc::clone(&middleware);
        let worker = thread::Builder::new()
            .name(CLIENT_THREAD_NAME.to_string())
            .spawn(move || handle_connection(client, routes, state, middleware));

        match worker {
            Ok(worker) => workers.push(worker),
            Err(_) => continue,
        }
    }

    // Finish active requests before returning from the server thread.
    for worker in workers {
        let _ = worker.join();
    }

    result
}
/// Removes and joins every worker thread that has already completed.
///
/// A finished `JoinHandle` is removed with `swap_remove`, avoiding the cost of shifting
/// the remainder of the vector. The index advances only when the current handle is
/// still running, because a removal places another element into the current slot. The
/// join result is ignored: a worker panic does not terminate the listener loop. Handles
/// for workers that have not yet finished remain in the vector and continue to count
/// toward the configured connection limit.
///
/// Internal examples:
/// - A completed worker is joined and removed before the next capacity check.
/// - A still-running worker remains tracked so the server cannot exceed its worker cap.
fn reap_workers(workers: &mut Vec<JoinHandle<()>>) {
    let mut index = 0;

    while index < workers.len() {
        if workers[index].is_finished() {
            let worker = workers.swap_remove(index);
            let _ = worker.join();
        } else {
            index += 1;
        }
    }
}

/// Sends the listener's overload response to a client that exceeded the worker limit.
///
/// The response is built through the same HTTP serializer used elsewhere, with status
/// `503 Service Unavailable`, the predefined short text body, and no application-added
/// headers. It is written using the bounded write helper, after which the socket is
/// explicitly shut down in both directions. Errors are ignored because this path is
/// already rejecting the connection and has no caller that can recover from a failed
/// client write.
///
/// Internal examples:
/// - When all worker slots are occupied, the next accepted stream is sent a 503.
/// - When the client disconnects before the response can be written, the helper still closes the stream.
fn write_service_unavailable(mut client: TcpStream) {
    let response = http_return!(
        HTTP_SERVICE_UNAVAILABLE,
        BODY_SERVICE_UNAVAILABLE.as_bytes(),
        CONTENT_TYPE_TEXT,
        &HashMap::<String, Vec<String>>::new(),
        true
    );

    let _ = write_all_timeout(&mut client, &response);
    let _ = client.shutdown(Shutdown::Both);
}

/// Adds a leading slash when a route registration or lookup omits one.
///
/// The function does not trim whitespace, collapse repeated slashes, decode percent
/// escapes, remove a trailing slash, or interpret route parameters. If the input
/// already begins with `/`, it is copied unchanged; otherwise exactly one slash is
/// prepended. Registration and route-management lookups share this helper so they use
/// the same key transformation.
///
/// Internal examples:
/// - `health` becomes `/health`.
/// - `/health` remains `/health`.
/// - `health/` becomes `/health/`; the trailing slash is preserved.
fn normalize_route(route: &str) -> String {
    if route.starts_with('/') {
        route.to_string()
    } else {
        format!("/{}", route)
    }
}

fn normalize_group_prefix(prefix: &str) -> String {
    let prefix = normalize_route(prefix);
    if prefix.len() > 1 {
        prefix.trim_end_matches('/').to_string()
    } else {
        prefix
    }
}

fn join_group_route(prefix: &str, route: &str) -> String {
    let route = normalize_route(route);
    if prefix == "/" {
        route
    } else {
        format!("{}{}", prefix.trim_end_matches('/'), route)
    }
}

fn route_segment_count(path: &str) -> usize {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .count()
}

fn route_group_matches(prefix: &str, path: &str) -> bool {
    let prefix_segments = prefix.split('/').filter(|segment| !segment.is_empty());
    let path_segments = path.split('/').filter(|segment| !segment.is_empty());
    let path_segments = path_segments.collect::<Vec<_>>();

    for (index, prefix_segment) in prefix_segments.enumerate() {
        if prefix_segment.starts_with('*') {
            return true;
        }

        let Some(path_segment) = path_segments.get(index) else {
            return false;
        };
        if prefix_segment.starts_with(':') {
            if path_segment.is_empty() {
                return false;
            }
        } else if prefix_segment != *path_segment {
            return false;
        }
    }
    true
}

/// Categories of failures that can occur while reading a request from a TCP stream.
///
/// This private enum distinguishes malformed input, header and body size limits,
/// unsupported transfer encoding, an expired read deadline, and other socket I/O
/// failures. Keeping these cases separate allows the connection worker to select an
/// appropriate HTTP status and short response body. It is intentionally not exposed as
/// a public application error type; handlers only receive requests that passed this
/// stage.
///
/// Examples of the mapping are: malformed request data becomes 400, an oversized
/// header becomes 431, an oversized body becomes 413, unsupported transfer encoding
/// becomes 501, and a read deadline becomes 408.
#[derive(Debug, PartialEq, Eq)]
enum RequestReadError {
    /// The bytes or request framing are malformed, incomplete, or otherwise invalid.
    BadRequest,
    /// The request header section exceeded the configured maximum header size.
    HeaderTooLarge,
    /// The declared request body length exceeded the configured maximum body size.
    BodyTooLarge,
    /// The request uses a transfer coding other than `chunked`.
    NotImplemented,
    /// The absolute deadline for receiving the complete request expired.
    TimedOut,
    /// A socket read or timeout-configuration operation failed for another I/O reason.
    Io,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestBodyFraming {
    ContentLength(usize),
    Chunked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RequestBodyMetadata {
    framing: RequestBodyFraming,
}

/// Maps a low-level request-read failure to the HTTP status and short text body.
///
/// This conversion is used before a full `BlankReq` exists, so it returns static
/// response components rather than constructing a response builder. Header-size and
/// body-size failures map to their corresponding client error statuses; unsupported
/// transfer encoding maps to 501; elapsed read deadlines map to 408. The I/O category
/// is currently represented as a bad request in the response mapping.
impl RequestReadError {
    /// Returns the HTTP status string and predefined text body for this read failure.
    ///
    /// The pair is consumed by the connection worker when it needs to reject a request
    /// before a `BlankReq` or application view exists. Returning static strings keeps
    /// this low-level error path allocation-free until the HTTP response buffer is
    /// assembled. Malformed and generic I/O failures become 400; size failures become
    /// 431 or 413; unsupported transfer encoding becomes 501; and an expired request
    /// read deadline becomes 408.
    ///
    /// For example, `HeaderTooLarge` maps to the header-fields-too-large status, while
    /// `TimedOut` maps to the request-timeout status.
    fn response(&self) -> (&'static str, &'static str) {
        match self {
            Self::BadRequest => (HTTP_BAD_REQUEST, BODY_BAD_REQUEST),
            Self::HeaderTooLarge => (HTTP_HEADER_FIELDS_TOO_LARGE, BODY_REQUEST_HEADERS_TOO_LARGE),
            Self::BodyTooLarge => (HTTP_PAYLOAD_TOO_LARGE, BODY_CONTENT_TOO_LARGE),
            Self::NotImplemented => (HTTP_NOT_IMPLEMENTED, BODY_TRANSFER_ENCODING_NOT_SUPPORTED),
            Self::TimedOut => (HTTP_REQUEST_TIMEOUT, BODY_REQUEST_TIMEOUT),
            Self::Io => (HTTP_BAD_REQUEST, BODY_BAD_REQUEST),
        }
    }
}

/// Test adapter that reads one request using the persistent-buffer reader.
///
/// The server uses [`read_http_request_buffered`] directly so it can retain bytes for
/// pipelined requests. This adapter exists for parser tests that expect an owned
/// one-request buffer and intentionally discards any following request bytes.
#[cfg(test)]
fn read_http_request(client: &mut TcpStream) -> Result<Option<Vec<u8>>, RequestReadError> {
    let mut pending = Vec::with_capacity(HTTP_BUFFER.len() * 2);
    let request_length = read_http_request_buffered(
        client,
        &mut pending,
        Duration::from_millis(HTTP_KEEP_ALIVE_IDLE_TIMEOUT_MS),
    )?;
    Ok(request_length.map(|length| pending[..length].to_vec()))
}

/// Reads one complete length- or chunked-framed request while preserving following bytes.
///
/// The reader accumulates through the header terminator, enforces header/body limits,
/// then reads either the declared length or through the chunked terminator. Bytes
/// received before the request end is known may include a subsequent pipelined request;
/// these stay in `pending` and the returned length identifies only the first request.
/// An absolute request deadline applies after the first byte; while the buffer is empty,
/// the supplied idle timeout is used and expiration closes the connection without an
/// error response.
fn read_http_request_buffered(
    client: &mut TcpStream,
    pending: &mut Vec<u8>,
    idle_timeout: Duration,
) -> Result<Option<usize>, RequestReadError> {
    let mut buffer = HTTP_BUFFER;
    let mut request_started = (!pending.is_empty()).then(Instant::now);
    let mut expected_length = None;
    let mut chunked_body_start = None;
    let mut framing_known = false;

    loop {
        if !framing_known {
            if let Some(header_end) = find_bytes(pending, HTTP_HEADER_END) {
                if header_end > MAX_HTTP_HEADER_SIZE {
                    return Err(RequestReadError::HeaderTooLarge);
                }

                let body_start = header_end + HTTP_HEADER_END.len();
                match request_body_metadata(&pending[..header_end])?.framing {
                    RequestBodyFraming::ContentLength(content_length) => {
                        if content_length > MAX_HTTP_BODY_SIZE {
                            return Err(RequestReadError::BodyTooLarge);
                        }
                        expected_length = Some(
                            body_start
                                .checked_add(content_length)
                                .ok_or(RequestReadError::BadRequest)?,
                        );
                    }
                    RequestBodyFraming::Chunked => chunked_body_start = Some(body_start),
                }
                framing_known = true;
            } else if pending.len() > MAX_HTTP_HEADER_SIZE {
                return Err(RequestReadError::HeaderTooLarge);
            }
        }

        if let Some(length) = expected_length
            && pending.len() >= length
        {
            return Ok(Some(length));
        }

        if let Some(body_start) = chunked_body_start
            && let Some((encoded_length, _)) = scan_chunked_body(&pending[body_start..])?
        {
            return Ok(Some(
                body_start
                    .checked_add(encoded_length)
                    .ok_or(RequestReadError::BadRequest)?,
            ));
        }

        let remaining = match request_started {
            Some(started) => Duration::from_millis(HTTP_REQUEST_TIMEOUT_MS)
                .checked_sub(started.elapsed())
                .ok_or(RequestReadError::TimedOut)?,
            None => idle_timeout,
        };
        if remaining.is_zero() {
            return if request_started.is_none() {
                Ok(None)
            } else {
                Err(RequestReadError::TimedOut)
            };
        }
        client
            .set_read_timeout(Some(remaining))
            .map_err(|_| RequestReadError::Io)?;

        let read_limit = expected_length
            .map(|length| length.saturating_sub(pending.len()).min(buffer.len()))
            .unwrap_or(buffer.len());
        match client.read(&mut buffer[..read_limit]) {
            Ok(0) if pending.is_empty() => return Ok(None),
            Ok(0) => return Err(RequestReadError::BadRequest),
            Ok(bytes_read) => {
                request_started.get_or_insert_with(Instant::now);
                pending.extend_from_slice(&buffer[..bytes_read]);
            }
            Err(error)
                if error.kind() == io::ErrorKind::TimedOut
                    || error.kind() == io::ErrorKind::WouldBlock =>
            {
                return if request_started.is_none() {
                    Ok(None)
                } else {
                    Err(RequestReadError::TimedOut)
                };
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(RequestReadError::Io),
        }
    }
}

/// Writes all response bytes before one absolute write deadline expires.
///
/// TCP writes may complete only part of the supplied buffer, so this helper tracks the
/// number of bytes already written and continues with the remaining slice. It retries
/// interrupted writes, treats a zero-byte write as `WriteZero`, and returns other I/O
/// errors to its caller. Before each write it updates the socket's write timeout to the
/// remaining portion of one deadline measured from the start of the operation. A slow
/// client therefore cannot extend the total write period indefinitely by making small
/// amounts of progress.
///
/// Internal examples:
/// - A sequence of partial writes is combined until the entire response has been sent.
/// - An interrupted write is retried without advancing the byte counter.
/// - If the absolute deadline expires, the helper returns a timed-out I/O error.
fn write_all_timeout(client: &mut TcpStream, content: &[u8]) -> io::Result<()> {
    let started = Instant::now();
    let timeout = Duration::from_millis(HTTP_WRITE_TIMEOUT_MS);
    let mut written = 0;

    while written < content.len() {
        let remaining = timeout
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))?;

        client.set_write_timeout(Some(remaining))?;

        match client.write(&content[written..]) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(bytes_written) => written += bytes_written,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }

    Ok(())
}

/// Determines the request body's framing from its headers.
///
/// The byte slice must contain the header section without the terminating blank line.
/// It is interpreted as UTF-8 and each field line after the request line must contain a
/// colon separator. Header names are compared case-insensitively after trimming. At
/// most one `Content-Length` field is accepted; its value must parse as `usize`. The
/// only supported transfer coding is `chunked`; it cannot be combined with a content
/// length.
///
/// The function does not read bytes from the socket and does not itself enforce the
/// maximum body limit; callers apply that limit using the returned length.
///
/// Internal examples:
/// - A single `Content-Length: 12` selects length framing with 12 bytes.
/// - No Content-Length selects zero-length framing.
/// - `Transfer-Encoding: chunked` selects chunked framing.
/// - Duplicate lengths, invalid numbers, malformed lines, or conflicting framing fail.
fn static_mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "txt" | "log" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

fn fnv_etag(bytes: &[u8]) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("\"{hash:016x}\"")
}

fn civil_from_unix_seconds(seconds: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (seconds / 86_400) as i64;
    let time = seconds % 86_400;
    let hour = time / 3600;
    let minute = (time % 3600) / 60;
    let second = time % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (
        year,
        month as u32,
        day as u32,
        hour as u32,
        minute as u32,
        second as u32,
    )
}

fn format_http_date(seconds: u64) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix_seconds(seconds);
    let unix_days = (seconds / 86_400) as i64;
    let weekday =
        ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][((unix_days % 7 + 7) % 7) as usize];
    let month_name = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{weekday}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        day,
        month_name[(month - 1) as usize],
        year,
        hour,
        minute,
        second
    )
}

fn last_modified(metadata: &fs::Metadata) -> Option<String> {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| format_http_date(duration.as_secs()))
}

fn safe_static_path(root: &Path, relative: &str) -> Option<PathBuf> {
    let relative = relative.replace('\\', "/");
    let mut candidate = root.to_path_buf();
    for component in relative.split('/') {
        if component.is_empty() {
            continue;
        }
        match component {
            "." => {}
            ".." => return None,
            _ => candidate.push(component),
        }
    }
    Some(candidate)
}

fn parse_byte_range(value: &str, length: usize) -> Option<(usize, usize)> {
    if length == 0 || value.contains(',') {
        return None;
    }
    let value = value.strip_prefix("bytes=")?.trim();
    let (start, end) = value.split_once('-')?;
    if start.is_empty() {
        let suffix = end.parse::<usize>().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = length.saturating_sub(suffix);
        return Some((start, length - 1));
    }
    let start = start.parse::<usize>().ok()?;
    if !end.is_empty() {
        let end = end.parse::<usize>().ok()?.min(length - 1);
        if start <= end {
            Some((start, end))
        } else {
            None
        }
    } else if start < length {
        Some((start, length - 1))
    } else {
        None
    }
}

fn if_none_match_matches(value: &str, etag: &str) -> bool {
    value.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || candidate == etag
    })
}

fn serve_static_request(request: &BlankReq, response: &mut BlankRes, root: &Path, relative: &str) {
    let Some(mut path) = safe_static_path(root, relative) else {
        response.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
        return;
    };

    let Ok(canonical_root) = fs::canonicalize(root) else {
        response.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
        return;
    };

    let Ok(mut canonical_path) = fs::canonicalize(&path) else {
        response.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
        return;
    };
    if !canonical_path.starts_with(&canonical_root) {
        response.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
        return;
    }

    let Ok(metadata) = fs::metadata(&canonical_path) else {
        response.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
        return;
    };
    if metadata.is_dir() {
        path = canonical_path.join("index.html");
        canonical_path = match fs::canonicalize(&path) {
            Ok(path) => path,
            Err(_) => {
                response.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
                return;
            }
        };
        if !canonical_path.starts_with(&canonical_root) {
            response.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
            return;
        }
    }

    let Ok(metadata) = fs::metadata(&canonical_path) else {
        response.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
        return;
    };
    if !metadata.is_file() {
        response.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
        return;
    }

    let Ok(bytes) = fs::read(&canonical_path) else {
        response.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
        return;
    };
    let etag = fnv_etag(&bytes);
    if request
        .header("If-None-Match")
        .is_some_and(|value| if_none_match_matches(value, &etag))
    {
        response.status(HTTP_NOT_MODIFIED).text("");
        response.set_header("ETag", etag);
        if let Some(date) = last_modified(&metadata) {
            response.set_header("Last-Modified", date);
        }
        return;
    }

    let modified = last_modified(&metadata);
    if let (Some(expected), Some(actual)) =
        (request.header("If-Modified-Since"), modified.as_deref())
        && expected.trim() == actual
    {
        response.status(HTTP_NOT_MODIFIED).text("");
        response.set_header("ETag", etag);
        response.set_header("Last-Modified", actual);
        return;
    }

    response
        .status(HTTP_OK)
        .binary(bytes.clone())
        .content_type(static_mime_type(&canonical_path))
        .set_header("ETag", etag)
        .set_header("Accept-Ranges", "bytes");
    if let Some(date) = modified {
        response.set_header("Last-Modified", date);
    }

    if let Some(range) = request.header("Range") {
        match parse_byte_range(range, bytes.len()) {
            Some((start, end)) => {
                response
                    .status(HTTP_PARTIAL_CONTENT)
                    .binary(bytes[start..=end].to_vec())
                    .content_type(static_mime_type(&canonical_path))
                    .set_header(
                        "Content-Range",
                        format!("bytes {}-{}/{}", start, end, bytes.len()),
                    );
            }
            None => {
                response
                    .status(HTTP_RANGE_NOT_SATISFIABLE)
                    .set_header("Content-Range", format!("bytes */{}", bytes.len()))
                    .text("Range Not Satisfiable");
            }
        }
    }
}

fn request_body_metadata(header: &[u8]) -> Result<RequestBodyMetadata, RequestReadError> {
    let header_text = std::str::from_utf8(header).map_err(|_| RequestReadError::BadRequest)?;
    let mut content_length = None;
    let mut transfer_encoding = None;
    let mut has_transfer_encoding = false;

    for line in header_text.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            return Err(RequestReadError::BadRequest);
        };

        let name = name.trim();
        let value = value.trim();

        if name.eq_ignore_ascii_case(HTTP_CONTENT_LENGTH_HEADER) {
            if content_length.is_some() {
                return Err(RequestReadError::BadRequest);
            }

            content_length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| RequestReadError::BadRequest)?,
            );
        }

        if name.eq_ignore_ascii_case(HTTP_TRANSFER_ENCODING_HEADER) {
            if has_transfer_encoding || value.is_empty() {
                return Err(RequestReadError::BadRequest);
            }
            has_transfer_encoding = true;
            transfer_encoding = Some(value);
        }
    }

    let framing = match transfer_encoding {
        Some(_) if content_length.is_some() => return Err(RequestReadError::BadRequest),
        Some(encoding) if encoding.eq_ignore_ascii_case("chunked") => RequestBodyFraming::Chunked,
        Some(_) => return Err(RequestReadError::NotImplemented),
        None => RequestBodyFraming::ContentLength(content_length.unwrap_or(0)),
    };

    Ok(RequestBodyMetadata { framing })
}

fn parse_chunk_size(line: &[u8]) -> Result<usize, RequestReadError> {
    let size = line.split(|byte| *byte == b';').next().unwrap_or_default();
    if size.is_empty() || line.iter().any(|byte| *byte < 0x20 || *byte > 0x7e) {
        return Err(RequestReadError::BadRequest);
    }

    let mut value = 0usize;
    for digit in size {
        let digit = match digit {
            b'0'..=b'9' => usize::from(*digit - b'0'),
            b'a'..=b'f' => usize::from(*digit - b'a' + 10),
            b'A'..=b'F' => usize::from(*digit - b'A' + 10),
            _ => return Err(RequestReadError::BadRequest),
        };
        value = value
            .checked_mul(16)
            .and_then(|value| value.checked_add(digit))
            .ok_or(RequestReadError::BodyTooLarge)?;
    }
    if value > MAX_HTTP_BODY_SIZE {
        return Err(RequestReadError::BodyTooLarge);
    }
    Ok(value)
}

fn scan_chunked_body(body: &[u8]) -> Result<Option<(usize, usize)>, RequestReadError> {
    let mut cursor = 0usize;
    let mut decoded_length = 0usize;
    let max_encoded_length = MAX_HTTP_BODY_SIZE.saturating_add(MAX_HTTP_HEADER_SIZE);

    loop {
        let Some(line_length) = find_bytes(&body[cursor..], b"\r\n") else {
            return if body.len().saturating_sub(cursor) > MAX_HTTP_HEADER_SIZE {
                Err(RequestReadError::HeaderTooLarge)
            } else {
                Ok(None)
            };
        };
        if line_length > MAX_HTTP_HEADER_SIZE {
            return Err(RequestReadError::HeaderTooLarge);
        }

        let chunk_size = parse_chunk_size(&body[cursor..cursor + line_length])?;
        cursor = cursor
            .checked_add(line_length + 2)
            .ok_or(RequestReadError::BadRequest)?;

        if chunk_size == 0 {
            let trailer_start = cursor;
            loop {
                let Some(trailer_length) = find_bytes(&body[cursor..], b"\r\n") else {
                    return if body.len().saturating_sub(cursor) > MAX_HTTP_HEADER_SIZE {
                        Err(RequestReadError::HeaderTooLarge)
                    } else {
                        Ok(None)
                    };
                };
                if cursor
                    .saturating_sub(trailer_start)
                    .saturating_add(trailer_length + 2)
                    > MAX_HTTP_HEADER_SIZE
                {
                    return Err(RequestReadError::HeaderTooLarge);
                }
                if trailer_length == 0 {
                    return Ok(Some((cursor + 2, decoded_length)));
                }

                let trailer = std::str::from_utf8(&body[cursor..cursor + trailer_length])
                    .map_err(|_| RequestReadError::BadRequest)?;
                let Some((name, value)) = trailer.split_once(':') else {
                    return Err(RequestReadError::BadRequest);
                };
                let name = name.trim();
                let value = value.trim();
                if !is_valid_header_name(name)
                    || !is_valid_header_value(value)
                    || name.eq_ignore_ascii_case(HTTP_CONTENT_LENGTH_HEADER)
                    || name.eq_ignore_ascii_case(HTTP_TRANSFER_ENCODING_HEADER)
                {
                    return Err(RequestReadError::BadRequest);
                }
                cursor += trailer_length + 2;
            }
        }

        decoded_length = decoded_length
            .checked_add(chunk_size)
            .filter(|length| *length <= MAX_HTTP_BODY_SIZE)
            .ok_or(RequestReadError::BodyTooLarge)?;
        let data_end = cursor
            .checked_add(chunk_size)
            .ok_or(RequestReadError::BodyTooLarge)?;
        let chunk_end = data_end
            .checked_add(2)
            .ok_or(RequestReadError::BodyTooLarge)?;
        if chunk_end > body.len() {
            return Ok(None);
        }
        if &body[data_end..chunk_end] != b"\r\n" {
            return Err(RequestReadError::BadRequest);
        }
        cursor = chunk_end;
        if cursor > max_encoded_length {
            return Err(RequestReadError::BodyTooLarge);
        }
    }
}

fn decode_chunked_body(body: &[u8]) -> Result<Vec<u8>, RequestReadError> {
    let (encoded_length, decoded_length) =
        scan_chunked_body(body)?.ok_or(RequestReadError::BadRequest)?;
    let mut decoded = Vec::with_capacity(decoded_length);
    let mut cursor = 0usize;
    while cursor < encoded_length {
        let line_length = find_bytes(&body[cursor..encoded_length], b"\r\n")
            .ok_or(RequestReadError::BadRequest)?;
        let chunk_size = parse_chunk_size(&body[cursor..cursor + line_length])?;
        cursor += line_length + 2;
        if chunk_size == 0 {
            break;
        }
        let data_end = cursor + chunk_size;
        decoded.extend_from_slice(&body[cursor..data_end]);
        cursor = data_end + 2;
    }
    Ok(decoded)
}

/// Finds the first start index of `needle` within `haystack`.
///
/// The search operates on bytes, so it can locate HTTP delimiters and multipart
/// boundaries without first converting payloads to text. The returned index is the
/// offset of the first matching window. An empty needle is deliberately treated as
/// not found, and a needle longer than the haystack also returns `None`.
///
/// Internal examples:
/// - Searching `b"abc--boundary"` for `b"--"` returns `Some(3)`.
/// - Searching for a missing delimiter, an empty delimiter, or a longer byte sequence returns `None`.
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }

    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Internal wrapper for a request that has passed HTTP parsing and validation.
///
/// This wrapper keeps the parser's result type distinct from the raw request buffer and
/// leaves room for internal parsing metadata to be added without changing the parser's
/// call sites. At present, it contains only the fully populated [`BlankReq`] that will be
/// passed to the route view. It is not part of the public API.
struct ParsedRequest {
    /// Fully parsed request data, ready for immutable access by a view function.
    request: BlankReq,
}

fn request_is_persistent(request: &BlankReq) -> bool {
    if request.headers.has_token(
        request.backing.as_ref(),
        HTTP_RESPONSE_CONNECTION,
        HTTP_CONNECTION_CLOSE,
    ) {
        return false;
    }
    match request.version() {
        "HTTP/1.1" => true,
        "HTTP/1.0" => request.headers.has_token(
            request.backing.as_ref(),
            HTTP_RESPONSE_CONNECTION,
            "keep-alive",
        ),
        _ => false,
    }
}

fn reuse_request_buffer(backing: Arc<Vec<u8>>, request_length: usize) -> Vec<u8> {
    match Arc::try_unwrap(backing) {
        Ok(mut buffer) => {
            buffer.drain(..request_length);
            buffer
        }
        Err(backing) => backing[request_length..].to_vec(),
    }
}

/// Validates and parses a complete HTTP request buffer into Blank's request model.
///
/// The function expects the complete request bytes returned by `read_http_request`,
/// including the request line, header terminator, and fully framed body. It first
/// locates the header boundary and decodes only the header section as UTF-8. The
/// request line must contain exactly three whitespace-separated parts: method, target,
/// and HTTP version. The version must be in the supported-version list. Methods in the
/// known HTTP-method list but outside the supported set are reported as not implemented;
/// unknown methods are reported as method not allowed. The request target must be an
/// origin-form path beginning with `/`.
///
/// Header lines must contain a name/value separator. Names are validated and
/// lowercased, values are trimmed, and repeated names accumulate multiple values. The
/// body framing metadata is checked again here so this parser remains guarded when
/// called directly from tests or other internal code. Length-framed bodies must contain
/// their declared bytes, and decoded bodies must not exceed the maximum body size.
///
/// After the body is ranged or decoded, the target is split into a path and an optional
/// query string. Query data is parsed with the URL-encoded parser. Form data is parsed only
/// when the first Content-Type value identifies URL-encoded form data or multipart
/// form data. Other content types leave the form map empty. The result contains a
/// `BlankReq` whose raw body, headers, route, query, and forms are consistent with the
/// same request buffer.
///
/// The error is a static HTTP status value, allowing `handle_connection` to choose the
/// short response body without allocating an error message.
///
/// Internal examples:
/// - A valid `GET /items?page=2 HTTP/1.1` produces route `/items` and query key `page`.
/// - A repeated header such as two `Accept` lines creates one lowercase key with two values.
/// - A target not beginning with `/`, unsupported version, malformed header, or incomplete body is rejected.
#[cfg(test)]
fn parse_http_request(request: &[u8]) -> Result<ParsedRequest, &'static str> {
    parse_http_request_backed(Arc::new(request.to_vec()), request.len())
}

fn request_line_ranges(line: &str) -> Option<[Range<usize>; 3]> {
    let mut ranges = Vec::with_capacity(3);
    let mut token_start = None;
    for (index, character) in line
        .char_indices()
        .chain(std::iter::once((line.len(), ' ')))
    {
        if character.is_whitespace() {
            if let Some(start) = token_start.take() {
                ranges.push(start..index);
            }
        } else if token_start.is_none() {
            token_start = Some(index);
        }
    }
    ranges.try_into().ok()
}

fn parse_http_request_backed(
    backing: Arc<Vec<u8>>,
    request_length: usize,
) -> Result<ParsedRequest, &'static str> {
    let request = backing.get(..request_length).ok_or(HTTP_BAD_REQUEST)?;
    // Find the end of the HTTP headers.
    let Some(header_end) = find_bytes(request, HTTP_HEADER_END) else {
        return Err(HTTP_BAD_REQUEST);
    };

    // Convert the header bytes into text.
    let header_text = std::str::from_utf8(&request[..header_end]).map_err(|_| HTTP_BAD_REQUEST)?;

    // The first line contains method, route, and version.
    let line_end = header_text.find('\n').unwrap_or(header_text.len());
    let line = header_text[..line_end].trim_end_matches('\r');
    let Some([method_range, target_range, version_range]) = request_line_ranges(line) else {
        return Err(HTTP_BAD_REQUEST);
    };
    let method = &line[method_range.clone()];
    let target = &line[target_range.clone()];
    let version = &line[version_range.clone()];

    // Check whether the HTTP version is supported.
    if !SUPPORTED_HTTP_VERSIONS.contains(&version) {
        return Err(HTTP_VERSION_NOT_SUPPORTED);
    }

    // Keep the existing Blank method handling.
    // Known but not implemented methods return 501.
    if !SUPPORTED_HTTP_METHODS.contains(&method) {
        if REAL_HTTP_METHODS.contains(&method) {
            return Err(HTTP_NOT_IMPLEMENTED);
        }

        return Err(HTTP_METHOD_NOT_ALLOWED);
    }

    // Routes must be origin-form paths beginning with a slash.
    if !target.starts_with('/') {
        return Err(HTTP_BAD_REQUEST);
    }

    let mut header_ranges = Vec::new();
    let mut header_offset = if line_end < header_text.len() {
        line_end + 1
    } else {
        header_text.len()
    };
    for line in header_text[header_offset..].split_inclusive('\n') {
        let line_start = header_offset;
        header_offset += line.len();
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        // Ignore empty lines inside the parsed header section.
        if line.trim().is_empty() {
            continue;
        }

        // Every header must contain a name and a value.
        let Some(colon) = line.find(':') else {
            return Err(HTTP_BAD_REQUEST);
        };

        let name_raw = &line[..colon];
        let value_raw = &line[colon + 1..];
        let name = name_raw.trim();
        let value = value_raw.trim();

        // Reject malformed header names and line breaks in values.
        if !is_valid_header_name(name) || !is_valid_header_value(value) {
            return Err(HTTP_BAD_REQUEST);
        }

        let name_start = line_start + name_raw.len() - name_raw.trim_start().len();
        let value_start = line_start + colon + 1 + value_raw.len() - value_raw.trim_start().len();
        header_ranges.push(HeaderRange {
            name: name_start..name_start + name.len(),
            value: value_start..value_start + value.len(),
        });
    }

    // The body length is checked again while parsing so this function
    // remains safe when it is called independently in tests.
    let framing = request_body_metadata(&request[..header_end])
        .map_err(|error| error.response().0)?
        .framing;
    let body_start = header_end + HTTP_HEADER_END.len();
    let body = match framing {
        RequestBodyFraming::ContentLength(content_length) => {
            if content_length > MAX_HTTP_BODY_SIZE {
                return Err(HTTP_PAYLOAD_TOO_LARGE);
            }
            let body_end = body_start
                .checked_add(content_length)
                .ok_or(HTTP_BAD_REQUEST)?;
            if request.len() < body_end {
                return Err(HTTP_BAD_REQUEST);
            }
            RequestBytes::Backed(body_start..body_end)
        }
        RequestBodyFraming::Chunked => RequestBytes::Owned(
            decode_chunked_body(&request[body_start..]).map_err(|error| error.response().0)?,
        ),
    };
    let body_bytes = body.as_slice(Some(&backing));

    // The query string is not part of the route registry key.
    let (path, query_string) = target.split_once('?').unwrap_or((target, ""));
    let query = parse_urlencoded(query_string.as_bytes()).map_err(|_| HTTP_BAD_REQUEST)?;
    let route_range = target_range.start..target_range.start + path.len();

    // Forms are parsed according to the request's content type.
    let mut forms = BlankForms::new();
    let headers = RequestHeaders::backed(header_ranges);

    if let Some(content_type) = headers.first_value(Some(&backing), HTTP_CONTENT_TYPE_HEADER) {
        let media_type = content_type.split(';').next().unwrap_or("").trim();

        if media_type.eq_ignore_ascii_case(CONTENT_TYPE_FORM_URLENCODED) {
            forms = parse_urlencoded(body_bytes).map_err(|_| HTTP_BAD_REQUEST)?;
        } else if media_type.eq_ignore_ascii_case(CONTENT_TYPE_MULTIPART_FORM_DATA) {
            forms = parse_multipart_form(body_bytes, content_type).map_err(|_| HTTP_BAD_REQUEST)?;
        }
    }

    Ok(ParsedRequest {
        request: BlankReq {
            method: RequestText::Backed(method_range),
            route: RequestText::Backed(route_range),
            params: HashMap::new(),
            version: RequestText::Backed(version_range),
            headers,
            body,
            backing: Some(backing),
            query,
            forms,
            state: RequestState::default(),
        },
    })
}

/// Parses an `application/x-www-form-urlencoded` byte sequence into a multi-value map.
///
/// The input is split on ampersands into field pairs. Each pair is split at its first
/// equals sign; a pair without an equals sign represents a key with an empty value.
/// Empty pairs are ignored. Both key and value are URL-decoded, then inserted through
/// `insert_form_value`, which enforces non-empty names, a maximum value size, and a
/// maximum number of distinct fields. Repeated names append another value instead of
/// replacing the previous one.
///
/// Invalid percent escapes, incomplete escape sequences, decoded non-UTF-8 data, empty
/// field names, and limit violations return `Err(())`. Empty input is valid and yields
/// an empty map. The same parser is used for query strings and URL-encoded request
/// bodies; the alias name `BlankForms` is also used as the internal map type for query
/// parsing.
///
/// Internal examples:
/// - `name=Kyam&city=Hyderabad` creates two single-value entries.
/// - `tag=rust&tag=web` stores two values under `tag`.
/// - `flag` stores an empty value for `flag`.
/// - `q=hello+world` decodes to `hello world`.
fn parse_urlencoded(input: &[u8]) -> Result<BlankForms, ()> {
    let mut values = BlankForms::new();

    if input.is_empty() {
        return Ok(values);
    }

    for pair in input.split(|byte| *byte == b'&') {
        if pair.is_empty() {
            continue;
        }

        let (name, value) = match pair.iter().position(|byte| *byte == b'=') {
            Some(index) => (&pair[..index], &pair[index + 1..]),
            None => (pair, &[][..]),
        };

        let name = url_decode(name).ok_or(())?;
        let value = url_decode(value).ok_or(())?;
        insert_form_value(&mut values, name, value)?;
    }

    Ok(values)
}

/// Decodes one URL-encoded component and requires the decoded bytes to be UTF-8.
///
/// A plus byte is converted to a space. A percent sign must be followed by two valid
/// hexadecimal digits; those digits are combined into one decoded byte. All other input
/// bytes are copied unchanged. After the scan, the resulting byte vector is converted
/// into a `String`. The function returns `None` for an incomplete or invalid percent
/// escape, a non-hexadecimal escape digit, or bytes that do not form valid UTF-8.
///
/// This is the component-level decoder used for both parameter names and values by
/// `parse_urlencoded`; it does not split pairs or handle ampersand/equal separators.
///
/// Internal examples:
/// - `b"hello+world"` becomes `Some("hello world")`.
/// - `b"%2Fitems"` becomes `Some("/items")`.
/// - `b"%Q0"` and an incomplete trailing percent escape return `None`.
fn url_decode(input: &[u8]) -> Option<String> {
    let mut decoded = Vec::with_capacity(input.len());
    let mut index = 0;

    while index < input.len() {
        match input[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' => {
                let high = *input.get(index + 1)?;
                let low = *input.get(index + 2)?;
                decoded.push((hex_value(high)? << 4) | hex_value(low)?);
                index += 3;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }

    String::from_utf8(decoded).ok()
}

/// Converts one ASCII hexadecimal digit into its numeric nibble value.
///
/// Decimal digits map to zero through nine, lowercase and uppercase letters `a` through
/// `f` map to ten through fifteen, and every other byte returns `None`. URL decoding
/// calls this helper twice for each percent escape and combines the two nibbles into a
/// decoded byte. The function does not accept prefixes such as `0x` or multibyte text.
///
/// Internal examples:
/// - `b'0'` maps to `Some(0)` and `b'9'` maps to `Some(9)`.
/// - `b'a'` and `b'F'` map to `Some(10)` and `Some(15)` respectively.
/// - `b'G'` and punctuation return `None`.
pub(crate) fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Inserts one decoded field value while enforcing the configured form limits.
///
/// A field name must not be empty. The UTF-8 byte length of its value must not exceed
/// `MAX_FORM_FIELD_SIZE`. When the name is new, the number of distinct keys must remain
/// below `MAX_FORM_FIELDS`; repeated occurrences of an existing key do not consume an
/// additional distinct-field slot. On success, the value is appended to the vector for
/// that name, preserving repeated-field order. Any rejected input returns `Err(())`
/// without inserting the rejected value.
///
/// Internal examples:
/// - Inserting `("tag", "rust")` followed by `("tag", "web")` gives two values under one key.
/// - Inserting a different name increases the number of distinct fields by one.
/// - An empty name, oversized value, or new key after the distinct-field limit is reached fails.
fn insert_form_value(forms: &mut BlankForms, name: String, value: String) -> Result<(), ()> {
    if name.is_empty() || value.len() > MAX_FORM_FIELD_SIZE {
        return Err(());
    }

    if !forms.contains_key(&name) && forms.len() >= MAX_FORM_FIELDS {
        return Err(());
    }

    forms.entry(name).or_default().push(value);
    Ok(())
}

/// Parses text fields from a `multipart/form-data` body.
///
/// The boundary is taken from the Content-Type parameter named `boundary`; surrounding
/// double quotes are removed from the parameter value. The parser searches the body for
/// each boundary marker, separates the part headers from the part payload, and reads the
/// `Content-Disposition` value to identify the field name. A part with a `filename`
/// parameter is treated as a file part and skipped. A text part must provide a `name`
/// parameter and contain valid UTF-8 text; the resulting field is inserted through the
/// same size and distinct-field limits used by URL-encoded data.
///
/// This is a text-field parser, not a general file-upload implementation. File bytes
/// are deliberately not returned, and part content is required to be UTF-8. Malformed
/// boundaries, missing disposition/name data for text parts, invalid UTF-8, or form
/// limit violations return `Err(())`.
///
/// Internal examples:
/// - A multipart part named `username` with a UTF-8 value is added to the returned map.
/// - A part whose disposition includes `filename="photo.png"` is skipped.
/// - A Content-Type without a non-empty boundary is rejected.
fn parse_multipart_form(body: &[u8], content_type: &str) -> Result<BlankForms, ()> {
    let boundary = content_type
        .split(';')
        .skip(1)
        .find_map(|parameter| {
            let (name, value) = parameter.trim().split_once('=')?;
            if name
                .trim()
                .eq_ignore_ascii_case(MULTIPART_BOUNDARY_PARAMETER)
            {
                Some(value.trim().trim_matches('"').to_string())
            } else {
                None
            }
        })
        .filter(|boundary| !boundary.is_empty())
        .ok_or(())?;

    let marker = format!("{}{}", MULTIPART_BOUNDARY_PREFIX, boundary).into_bytes();
    let mut forms = BlankForms::new();
    let mut cursor = 0;

    loop {
        let marker_start = find_bytes(&body[cursor..], &marker)
            .map(|offset| cursor + offset)
            .ok_or(())?;
        let mut part_start = marker_start + marker.len();

        // The final marker ends with two hyphens.
        if body.get(part_start..part_start + MULTIPART_FINAL_MARKER.len())
            == Some(MULTIPART_FINAL_MARKER)
        {
            break;
        }

        if body.get(part_start..part_start + HTTP_LINE_END.len()) != Some(HTTP_LINE_END) {
            return Err(());
        }

        part_start += HTTP_LINE_END.len();

        let next_marker = find_bytes(&body[part_start..], &marker)
            .map(|offset| part_start + offset)
            .ok_or(())?;

        if next_marker < part_start + 2 {
            return Err(());
        }

        // The CRLF immediately before the next boundary is not field content.
        let part_end = next_marker - 2;
        let part = &body[part_start..part_end];
        let header_end = find_bytes(part, HTTP_HEADER_END).ok_or(())?;
        let part_headers = std::str::from_utf8(&part[..header_end]).map_err(|_| ())?;
        let disposition = part_headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case(HTTP_CONTENT_DISPOSITION_HEADER)
                    .then_some(value.trim())
            })
            .ok_or(())?;

        // File parts need a dedicated binary upload API, so they are skipped.
        if !disposition_parameter_exists(disposition, MULTIPART_FILENAME_PARAMETER) {
            let name = disposition_parameter(disposition, MULTIPART_NAME_PARAMETER).ok_or(())?;
            let value = std::str::from_utf8(&part[header_end + HTTP_HEADER_END.len()..])
                .map_err(|_| ())?
                .to_string();
            insert_form_value(&mut forms, name, value)?;
        }

        cursor = next_marker;
    }

    Ok(forms)
}

/// Extracts one semicolon-separated parameter from a Content-Disposition value.
///
/// The helper ignores the first segment, which normally contains the disposition type,
/// then scans the remaining segments for a `name=value` pair whose parameter name
/// matches `key` case-insensitively. Whitespace around each segment and around the name
/// and value is trimmed. Surrounding double-quote characters are trimmed from the
/// value. This lightweight parser does not implement quoted-string escaping or a full
/// MIME parameter grammar.
///
/// Internal examples:
/// - `form-data; name="username"` yields `username` for key `name`.
/// - `form-data; filename=avatar.png` yields `avatar.png` for key `filename`.
/// - A missing parameter or segment without `=` returns `None`.
fn disposition_parameter(disposition: &str, key: &str) -> Option<String> {
    disposition.split(';').skip(1).find_map(|parameter| {
        let (name, value) = parameter.trim().split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case(key)
            .then(|| value.trim().trim_matches('"').to_string())
    })
}

/// Reports whether `disposition_parameter` can extract the requested parameter.
///
/// This is a convenience predicate used to distinguish multipart file parts from text
/// fields. It delegates parsing to `disposition_parameter`, so its matching is
/// case-insensitive for the parameter name and follows the same simple semicolon-split
/// rules. A present parameter with an empty value still counts as present because the
/// underlying parser returns `Some("")` for it.
///
/// Internal examples:
/// - A disposition containing `filename="report.txt"` returns `true` for `filename`.
/// - A disposition containing only `name="notes"` returns `false` for `filename`.
fn disposition_parameter_exists(disposition: &str, key: &str) -> bool {
    disposition_parameter(disposition, key).is_some()
}

/// Processes one accepted TCP connection from request read through response shutdown.
///
/// Each connection runs on a worker thread created by `run_server`. The function first
/// enables TCP_NODELAY and installs the write timeout, then reads requests until
/// persistence is disabled, the idle timeout expires, a request fails, or the
/// per-connection cap is reached. A client that closes without sending bytes ends the
/// worker quietly; a read failure is mapped to a short HTTP error response.
///
/// A successfully read buffer is parsed into `BlankReq`. On parse failure, the function
/// chooses the standard short body for the corresponding status and serializes the
/// error response. On parse success, it creates a default `BlankRes`, looks up the
/// request path in the immutable route snapshot, and invokes the matching function
/// pointer. If no route exists, it configures a 404 response. The response advertises
/// the matching connection policy; each request is dispatched before the next request
/// is parsed, so pipelined requests retain response order.
///
/// Internal examples:
/// - A parsed request matching `/health` invokes the `/health` view with request and response references.
/// - A syntactically valid request for an unregistered path receives a 404 response.
/// - A malformed or oversized request is answered before any view is invoked.
fn handle_connection(
    mut client: TcpStream,
    routes: Arc<Router>,
    state: Option<SharedState>,
    middleware: Arc<MiddlewareConfig>,
) {
    // Let the operating system optimize small request/response exchanges.
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(Duration::from_millis(HTTP_REQUEST_TIMEOUT_MS)));
    let _ = client.set_write_timeout(Some(Duration::from_millis(HTTP_WRITE_TIMEOUT_MS)));

    let mut pending = Vec::with_capacity(HTTP_BUFFER.len() * 2);
    for request_index in 0..HTTP_MAX_REQUESTS_PER_CONNECTION {
        let request_length = match read_http_request_buffered(
            &mut client,
            &mut pending,
            Duration::from_millis(HTTP_KEEP_ALIVE_IDLE_TIMEOUT_MS),
        ) {
            Ok(Some(length)) => length,
            Ok(None) => break,
            Err(error) => {
                let (status, body) = error.response();
                let response = http_return!(
                    status,
                    body.as_bytes(),
                    CONTENT_TYPE_TEXT,
                    &HashMap::<String, Vec<String>>::new(),
                    true
                );
                let _ = write_all_timeout(&mut client, &response);
                break;
            }
        };
        let backing = Arc::new(std::mem::take(&mut pending));
        let is_head_request = backing[..request_length].starts_with(b"HEAD ");

        let (response, keep_alive, stream) =
            match parse_http_request_backed(Arc::clone(&backing), request_length) {
                Ok(mut request) => {
                    request.request.state = RequestState(state.clone());
                    let keep_alive = request_is_persistent(&request.request)
                        && request_index + 1 < HTTP_MAX_REQUESTS_PER_CONNECTION;

                    let mut out = BlankRes::new();
                    let groups = middleware.groups_for_path(request.request.route());
                    let mut short_circuit = false;

                    for hook in &middleware.before {
                        if hook(&request.request, &mut out) {
                            short_circuit = true;
                            break;
                        }
                    }
                    if !short_circuit {
                        'groups: for group in &groups {
                            for hook in &group.before {
                                if hook(&request.request, &mut out) {
                                    short_circuit = true;
                                    break 'groups;
                                }
                            }
                        }
                    }

                    if !short_circuit {
                        match routes.resolve(request.request.route(), request.request.method()) {
                            Ok(RouteMatch::View { view, params }) => {
                                request.request.params = params;
                                view(&request.request, &mut out);
                            }
                            Ok(RouteMatch::AsyncView { params, .. }) => {
                                request.request.params = params;
                                out.status(HTTP_NOT_IMPLEMENTED).text(BODY_NOT_IMPLEMENTED);
                            }
                            Ok(RouteMatch::MethodNotAllowed { allowed, params }) => {
                                request.request.params = params;
                                out.method_not_allowed()
                                    .set_header("Allow", allowed.join(", "));
                            }
                            Ok(RouteMatch::NotFound) => {
                                out.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
                            }
                            Err(()) => {
                                out.bad_request();
                            }
                        }
                    }

                    for group in groups.iter().rev() {
                        for hook in &group.after {
                            hook(&request.request, &mut out);
                        }
                    }
                    for hook in &middleware.after {
                        hook(&request.request, &mut out);
                    }

                    let connection = if keep_alive {
                        "keep-alive"
                    } else {
                        HTTP_CONNECTION_CLOSE
                    };
                    let (response, stream) = serialize_response(&out, is_head_request, connection);
                    (response, keep_alive, stream)
                }
                Err(status) => {
                    let body = match status {
                        HTTP_BAD_REQUEST => BODY_BAD_REQUEST,
                        HTTP_VERSION_NOT_SUPPORTED => BODY_HTTP_VERSION_NOT_SUPPORTED,
                        HTTP_NOT_IMPLEMENTED => BODY_NOT_IMPLEMENTED,
                        HTTP_METHOD_NOT_ALLOWED => BODY_METHOD_NOT_ALLOWED,
                        HTTP_PAYLOAD_TOO_LARGE => BODY_CONTENT_TOO_LARGE,
                        _ => BODY_REQUEST_ERROR,
                    };

                    (
                        http_return!(
                            status,
                            body.as_bytes(),
                            CONTENT_TYPE_TEXT,
                            &HashMap::<String, Vec<String>>::new(),
                            !is_head_request
                        ),
                        false,
                        None,
                    )
                }
            };

        // A failed client write ends this connection worker.
        if write_all_timeout(&mut client, &response).is_err() {
            break;
        }
        if let Some(stream) = stream
            && write_chunked_stream_timeout(&mut client, &stream).is_err()
        {
            break;
        }
        if !keep_alive {
            break;
        }
        pending = reuse_request_buffer(backing, request_length);
    }

    let _ = client.shutdown(Shutdown::Both);
}

#[cfg(target_os = "linux")]
async fn handle_connection_rt(
    mut client: RuntimeTcpStream,
    routes: Arc<Router>,
    state: Option<SharedState>,
    middleware: Arc<MiddlewareConfig>,
    timers: TimerHandle,
    _active: ActiveConnection,
) {
    let mut pending = Vec::with_capacity(HTTP_BUFFER.len() * 2);
    for request_index in 0..HTTP_MAX_REQUESTS_PER_CONNECTION {
        let request_length = match read_http_request_rt(
            &mut client,
            &timers,
            &mut pending,
            Duration::from_millis(HTTP_KEEP_ALIVE_IDLE_TIMEOUT_MS),
        )
        .await
        {
            Ok(Some(length)) => length,
            Ok(None) => return,
            Err(error) => {
                let (status, body) = error.response();
                let response = http_return!(
                    status,
                    body.as_bytes(),
                    CONTENT_TYPE_TEXT,
                    &HashMap::<String, Vec<String>>::new(),
                    true
                );
                let write = client.write_all(&response);
                let _ = timers
                    .timeout(write, Duration::from_millis(HTTP_WRITE_TIMEOUT_MS))
                    .await;
                return;
            }
        };
        let backing = Arc::new(std::mem::take(&mut pending));
        let is_head_request = backing[..request_length].starts_with(b"HEAD ");

        let (response, keep_alive, stream) =
            match parse_http_request_backed(Arc::clone(&backing), request_length) {
                Ok(mut request) => {
                    request.request.state = RequestState(state.clone());
                    let keep_alive = request_is_persistent(&request.request)
                        && request_index + 1 < HTTP_MAX_REQUESTS_PER_CONNECTION;
                    let mut out = BlankRes::new();
                    let groups = middleware.groups_for_path(request.request.route());
                    let mut short_circuit = false;

                    for hook in &middleware.before {
                        if hook(&request.request, &mut out) {
                            short_circuit = true;
                            break;
                        }
                    }
                    if !short_circuit {
                        'groups: for group in &groups {
                            for hook in &group.before {
                                if hook(&request.request, &mut out) {
                                    short_circuit = true;
                                    break 'groups;
                                }
                            }
                        }
                    }

                    if !short_circuit {
                        match routes.resolve(request.request.route(), request.request.method()) {
                            Ok(RouteMatch::View { view, params }) => {
                                request.request.params = params;
                                view(&request.request, &mut out);
                            }
                            Ok(RouteMatch::AsyncView { view, params }) => {
                                request.request.params = params;
                                out = view(request.request.clone(), out).await;
                            }
                            Ok(RouteMatch::MethodNotAllowed { allowed, params }) => {
                                request.request.params = params;
                                out.method_not_allowed()
                                    .set_header("Allow", allowed.join(", "));
                            }
                            Ok(RouteMatch::NotFound) => {
                                out.status(HTTP_NOT_FOUND).text(BODY_NOT_FOUND);
                            }
                            Err(()) => {
                                out.bad_request();
                            }
                        }
                    }

                    for group in groups.iter().rev() {
                        for hook in &group.after {
                            hook(&request.request, &mut out);
                        }
                    }
                    for hook in &middleware.after {
                        hook(&request.request, &mut out);
                    }

                    let connection = if keep_alive {
                        "keep-alive"
                    } else {
                        HTTP_CONNECTION_CLOSE
                    };
                    let (response, stream) = serialize_response(&out, is_head_request, connection);
                    (response, keep_alive, stream)
                }
                Err(status) => {
                    let body = match status {
                        HTTP_BAD_REQUEST => BODY_BAD_REQUEST,
                        HTTP_VERSION_NOT_SUPPORTED => BODY_HTTP_VERSION_NOT_SUPPORTED,
                        HTTP_NOT_IMPLEMENTED => BODY_NOT_IMPLEMENTED,
                        HTTP_METHOD_NOT_ALLOWED => BODY_METHOD_NOT_ALLOWED,
                        HTTP_PAYLOAD_TOO_LARGE => BODY_CONTENT_TOO_LARGE,
                        _ => BODY_REQUEST_ERROR,
                    };
                    (
                        http_return!(
                            status,
                            body.as_bytes(),
                            CONTENT_TYPE_TEXT,
                            &HashMap::<String, Vec<String>>::new(),
                            !is_head_request
                        ),
                        false,
                        None,
                    )
                }
            };

        let write = client.write_all(&response);
        if !matches!(
            timers
                .timeout(write, Duration::from_millis(HTTP_WRITE_TIMEOUT_MS))
                .await,
            Ok(Ok(()))
        ) {
            return;
        }
        if let Some(stream) = stream
            && write_chunked_stream_rt(&mut client, &timers, &stream)
                .await
                .is_err()
        {
            return;
        }
        if !keep_alive {
            return;
        }
        pending = reuse_request_buffer(backing, request_length);
    }
}

#[cfg(target_os = "linux")]
async fn read_http_request_rt(
    client: &mut RuntimeTcpStream,
    timers: &TimerHandle,
    pending: &mut Vec<u8>,
    idle_timeout: Duration,
) -> Result<Option<usize>, RequestReadError> {
    let mut buffer = HTTP_BUFFER;
    let mut request_started = (!pending.is_empty()).then(Instant::now);
    let mut expected_length = None;
    let mut chunked_body_start = None;
    let mut framing_known = false;

    loop {
        if !framing_known {
            if let Some(header_end) = find_bytes(pending, HTTP_HEADER_END) {
                if header_end > MAX_HTTP_HEADER_SIZE {
                    return Err(RequestReadError::HeaderTooLarge);
                }
                let body_start = header_end + HTTP_HEADER_END.len();
                match request_body_metadata(&pending[..header_end])?.framing {
                    RequestBodyFraming::ContentLength(content_length) => {
                        if content_length > MAX_HTTP_BODY_SIZE {
                            return Err(RequestReadError::BodyTooLarge);
                        }
                        expected_length = Some(
                            body_start
                                .checked_add(content_length)
                                .ok_or(RequestReadError::BadRequest)?,
                        );
                    }
                    RequestBodyFraming::Chunked => chunked_body_start = Some(body_start),
                }
                framing_known = true;
            } else if pending.len() > MAX_HTTP_HEADER_SIZE {
                return Err(RequestReadError::HeaderTooLarge);
            }
        }
        if let Some(length) = expected_length
            && pending.len() >= length
        {
            return Ok(Some(length));
        }

        if let Some(body_start) = chunked_body_start
            && let Some((encoded_length, _)) = scan_chunked_body(&pending[body_start..])?
        {
            return Ok(Some(
                body_start
                    .checked_add(encoded_length)
                    .ok_or(RequestReadError::BadRequest)?,
            ));
        }

        let remaining = match request_started {
            Some(started) => Duration::from_millis(HTTP_REQUEST_TIMEOUT_MS)
                .checked_sub(started.elapsed())
                .ok_or(RequestReadError::TimedOut)?,
            None => idle_timeout,
        };
        if remaining.is_zero() {
            return if request_started.is_none() {
                Ok(None)
            } else {
                Err(RequestReadError::TimedOut)
            };
        }

        let read_limit = expected_length
            .map(|length| length.saturating_sub(pending.len()).min(buffer.len()))
            .unwrap_or(buffer.len());
        let read = client.read(&mut buffer[..read_limit]);
        match timers.timeout(read, remaining).await {
            Ok(Ok(0)) if pending.is_empty() => return Ok(None),
            Ok(Ok(0)) => return Err(RequestReadError::BadRequest),
            Ok(Ok(bytes_read)) => {
                request_started.get_or_insert_with(Instant::now);
                pending.extend_from_slice(&buffer[..bytes_read]);
                continue;
            }
            Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
            Ok(Err(_)) => return Err(RequestReadError::Io),
            Err(TimeoutError::Elapsed) if request_started.is_none() => return Ok(None),
            Err(TimeoutError::Elapsed) => return Err(RequestReadError::TimedOut),
            Err(TimeoutError::Timer(_)) => return Err(RequestReadError::Io),
        };
    }
}

#[cfg(all(test, target_os = "linux"))]
mod runtime_server_tests {
    use super::*;
    use crate::runtime::executor::{TaskJoinError, TaskJoinHandle};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::task::{Context, Poll, Wake, Waker};

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct NotifyWake(mpsc::Sender<()>);

    impl Wake for NotifyWake {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }

    fn wait_join<T>(join: TaskJoinHandle<T>) -> Result<T, TaskJoinError> {
        let (sender, receiver) = mpsc::channel();
        let waker = Waker::from(Arc::new(NotifyWake(sender)));
        let mut context = Context::from_waker(&waker);
        let mut join = Box::pin(join);
        loop {
            match Pin::new(&mut join).poll(&mut context) {
                Poll::Ready(result) => return result,
                Poll::Pending => receiver
                    .recv_timeout(Duration::from_secs(2))
                    .expect("runtime task should wake its join handle"),
            }
        }
    }

    #[test]
    fn runtime_dispatches_async_and_synchronous_routes() {
        async fn async_view(_: BlankReq, mut response: BlankRes) -> BlankRes {
            response.text("async response");
            response
        }
        fn sync_view(_: &BlankReq, response: &mut BlankRes) {
            response.text("sync response");
        }

        let executor = Executor::new(2).unwrap();
        let mut listener = executor.tcp_listener(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let mut app = Blank::new();
        app.route_method_async("/async", "GET", async_view)
            .route_func("/sync", sync_view);
        let routes = Arc::new(app.router.clone());
        let middleware = Arc::new(app.middleware.clone());
        let timers = executor.timer_handle();

        for (path, expected) in [("/async", "async response"), ("/sync", "sync response")] {
            let mut client = TcpStream::connect(address).unwrap();
            write!(
                client,
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let (stream, _) = executor.block_on(listener.accept()).unwrap();
            let task = executor.spawn(handle_connection_rt(
                stream,
                Arc::clone(&routes),
                app.state.clone(),
                Arc::clone(&middleware),
                timers.clone(),
                ActiveConnection(Arc::new(AtomicUsize::new(1))),
            ));

            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.contains(expected));
            assert_eq!(wait_join(task), Ok(()));
        }
    }

    #[test]
    fn runtime_server_decodes_chunked_request_bodies() {
        let executor = Executor::new(2).unwrap();
        let mut listener = executor.tcp_listener(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let mut app = Blank::new();
        app.route_func("/upload", |request, response: &mut BlankRes| {
            response.text(request.body_text().unwrap());
        });
        let routes = Arc::new(app.router.clone());
        let middleware = Arc::new(app.middleware.clone());
        let timers = executor.timer_handle();

        let mut client = TcpStream::connect(address).unwrap();
        client
            .write_all(
                b"POST /upload HTTP/1.1\r\nHost: localhost\r\n\
                  Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                  4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n",
            )
            .unwrap();
        let (stream, _) = executor.block_on(listener.accept()).unwrap();
        let task = executor.spawn(handle_connection_rt(
            stream,
            routes,
            app.state.clone(),
            middleware,
            timers,
            ActiveConnection(Arc::new(AtomicUsize::new(1))),
        ));

        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.ends_with("Wikipedia"));
        assert_eq!(wait_join(task), Ok(()));
    }

    #[test]
    fn runtime_server_streams_response_chunks() {
        let executor = Executor::new(2).unwrap();
        let mut listener = executor.tcp_listener(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let mut app = Blank::new();
        app.route_func("/stream", |_, response: &mut BlankRes| {
            response.stream([b"runtime ".to_vec(), b"stream".to_vec()]);
        });
        let routes = Arc::new(app.router.clone());
        let middleware = Arc::new(app.middleware.clone());
        let timers = executor.timer_handle();

        let mut client = TcpStream::connect(address).unwrap();
        client
            .write_all(b"GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let (stream, _) = executor.block_on(listener.accept()).unwrap();
        let task = executor.spawn(handle_connection_rt(
            stream,
            routes,
            app.state.clone(),
            middleware,
            timers,
            ActiveConnection(Arc::new(AtomicUsize::new(1))),
        ));

        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        let header_end = find_bytes(&response, HTTP_HEADER_END).unwrap();
        let headers = std::str::from_utf8(&response[..header_end]).unwrap();
        assert!(headers.contains("Transfer-Encoding: chunked\r\n"));
        assert!(response.ends_with(b"8\r\nruntime \r\n6\r\nstream\r\n0\r\n\r\n"));
        assert_eq!(wait_join(task), Ok(()));
    }

    #[test]
    fn runtime_server_handles_pipelined_requests_in_order() {
        fn first_view(_: &BlankReq, response: &mut BlankRes) {
            response.text("first");
        }
        fn second_view(_: &BlankReq, response: &mut BlankRes) {
            response.text("second");
        }

        let executor = Executor::new(2).unwrap();
        let mut listener = executor.tcp_listener(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let mut app = Blank::new();
        app.route_func("/first", first_view)
            .route_func("/second", second_view);
        let routes = Arc::new(app.router.clone());
        let middleware = Arc::new(app.middleware.clone());
        let timers = executor.timer_handle();
        let mut client = TcpStream::connect(address).unwrap();
        write!(
            client,
            "GET /first HTTP/1.1\r\nHost: localhost\r\n\r\n\
             GET /second HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let (stream, _) = executor.block_on(listener.accept()).unwrap();
        let task = executor.spawn(handle_connection_rt(
            stream,
            routes,
            app.state.clone(),
            middleware,
            timers,
            ActiveConnection(Arc::new(AtomicUsize::new(1))),
        ));

        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert_eq!(response.matches("HTTP/1.1 200 OK").count(), 2);
        assert!(response.contains("Connection: keep-alive\r\n"));
        assert!(response.contains("Connection: close\r\n"));
        assert!(response.find("first").unwrap() < response.find("second").unwrap());
        assert_eq!(wait_join(task), Ok(()));
    }

    #[test]
    fn executor_shutdown_cancels_an_in_flight_async_request() {
        let executor = Executor::new(2).unwrap();
        let mut listener = executor.tcp_listener(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (started, started_receiver) = mpsc::channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let handler_dropped = Arc::clone(&dropped);
        let mut app = Blank::new();
        app.route_method_async("/pending", "GET", move |_, _| {
            let started = started.clone();
            let dropped = Arc::clone(&handler_dropped);
            async move {
                let _drop_flag = DropFlag(dropped);
                started.send(()).unwrap();
                std::future::pending::<BlankRes>().await
            }
        });
        let routes = Arc::new(app.router.clone());
        let middleware = Arc::new(app.middleware.clone());
        let timers = executor.timer_handle();

        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(
            client,
            "GET /pending HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let (stream, _) = executor.block_on(listener.accept()).unwrap();
        let task = executor.spawn(handle_connection_rt(
            stream,
            routes,
            app.state.clone(),
            middleware,
            timers,
            ActiveConnection(Arc::new(AtomicUsize::new(1))),
        ));

        started_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("async route should begin before executor shutdown");
        drop(executor);

        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(wait_join(task), Err(TaskJoinError));
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(
            response.is_empty(),
            "cancelled request must not write a response"
        );
    }
}

/// Constructs a default-host `Blank` configuration from a TCP port value.
///
/// This conversion is a compact alternative to calling `Blank::new()` and then
/// `port(...)`. It uses the same default localhost host and starts with an empty route
/// registry. As with the regular constructor, it only creates configuration; it does
/// not bind the port or start the server.
///
/// # Examples
///
/// ```text
/// use blank_web::{Blank, Port};
/// let app = Blank::from(8080 as Port);
/// assert_eq!(app.get_port(), 8080);
/// assert_eq!(app.get_host(), "localhost");
/// ```
///
/// ```
/// use blank_web::Blank;
/// let app: Blank = 9000u16.into();
/// assert_eq!(app.get_port(), 9000);
/// ```
impl From<Port> for Blank {
    /// Converts a port number into a new server configuration.
    ///
    /// The resulting value uses the default host and an empty router, just like
    /// `Blank::new()` followed by `port(port)`. This is only a configuration
    /// conversion: it does not reserve the port or start a listener. The operating
    /// system checks the address when one of the serving methods is called.
    ///
    /// Examples:
    /// - `Blank::from(8080u16)` creates a configuration whose requested port is 8080.
    /// - `let app: Blank = 0u16.into()` requests an operating-system-selected port.
    fn from(port: Port) -> Self {
        Self {
            tcp_port: port,
            host: LOCALHOST.to_string(),
            router: Router::default(),
            state: None,
            middleware: MiddlewareConfig::default(),
        }
    }
}

/// Makes `Blank::default()` equivalent to [`Blank::new`].
///
/// The default server uses the framework's default port and localhost host and has no
/// registered routes. Like `new`, this is configuration-only construction; it does not
/// open a socket or spawn a thread.
///
/// # Examples
///
/// ```
/// use blank_web::Blank;
/// let app = Blank::default();
/// assert_eq!(app.get_port(), 7600);
/// assert_eq!(app.route_count(), 0);
/// ```
///
/// ```
/// use blank_web::{Blank, BlankReq, BlankRes};
/// fn index(_: &BlankReq, out: &mut BlankRes) { out.text("default"); }
/// let mut app = Blank::default();
/// app.route_func("/", index);
/// assert!(app.has_route("/"));
/// ```
impl Default for Blank {
    /// Returns the same configuration as [`Blank::new`].
    ///
    /// The value contains the default host and port with no registered routes. No
    /// network operation occurs during default construction.
    ///
    /// Examples: `Blank::default()` is ready for configuration, and
    /// `Blank::default().get_port()` reads its configured default port.
    fn default() -> Self {
        Self::new()
    }
}

// The shared test macro is expanded inside this child module so its tests can access
// private implementation details without exposing those details in Blank's public API.
/// Module-local test entry point for the server implementation.
///
/// The shared `server_tests!` macro is expanded inside this module so its test code can
/// access private fields, constructors, parsing helpers, and implementation details
/// that are intentionally unavailable to applications. These tests exercise internal
/// behavior without making those implementation details part of Blank's public API.
#[cfg(test)]
mod tests {
    use crate::server_tests;

    server_tests!();
}
