//! One request at a time.

use std::{
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use crate::{
    Error, NO_PROXY, UNSUPPORTED,
    transfer::{self, Pool},
};

#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum InfoType {
    Text,
    HeaderIn,
    HeaderOut,
    DataIn,
    DataOut,
    SslDataIn,
    SslDataOut,
}

#[derive(Clone, Copy, Debug)]
pub enum HttpVersion {
    V11,
    V2,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SslVersion {
    Default,
    Tlsv1,
    Sslv2,
    Sslv3,
    Tlsv10,
    Tlsv11,
    Tlsv12,
    Tlsv13,
}

#[derive(Clone, Copy, Debug)]
pub enum ProxyType {
    Http,
    Socks4,
    Socks5,
    Socks4a,
    Socks5Hostname,
}

#[derive(Debug)]
pub enum ReadError {
    Abort,
    Pause,
}

#[derive(Debug)]
pub enum WriteError {
    Pause,
}

/// Fields of a request.
#[derive(Default)]
pub struct List(Vec<String>);

impl List {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, field: &str) -> Result<(), Error> {
        self.0.push(field.to_owned());
        Ok(())
    }
}

/// Revoked certificates are not looked up, whatever this says.
#[derive(Clone, Default)]
pub struct SslOpt(());

impl SslOpt {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn no_revoke(&mut self, _: bool) -> &mut Self {
        self
    }
}

/// How to log in at a proxy. There are none.
#[derive(Clone, Default)]
pub struct Auth(());

impl Auth {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn basic(&mut self, _: bool) -> &mut Self {
        self
    }

    pub fn digest(&mut self, _: bool) -> &mut Self {
        self
    }

    pub fn digest_ie(&mut self, _: bool) -> &mut Self {
        self
    }

    pub fn gssnegotiate(&mut self, _: bool) -> &mut Self {
        self
    }

    pub fn ntlm(&mut self, _: bool) -> &mut Self {
        self
    }

    pub fn aws_sigv4(&mut self, _: bool) -> &mut Self {
        self
    }
}

pub trait Handler {
    fn write(&mut self, data: &[u8]) -> Result<usize, WriteError> {
        Ok(data.len())
    }

    fn read(&mut self, _: &mut [u8]) -> Result<usize, ReadError> {
        Ok(0)
    }

    fn header(&mut self, _: &[u8]) -> bool {
        true
    }

    fn debug(&mut self, _: InfoType, _: &[u8]) {}

    fn progress(&mut self, _dltotal: f64, _dlnow: f64, _ultotal: f64, _ulnow: f64) -> bool {
        true
    }
}

/// What to ask for, and how.
#[derive(Default)]
pub(crate) struct Request {
    pub url: String,
    pub method: String,
    /// Whether the method was given by name, and stays the same when the answer is elsewhere.
    pub is_custom: bool,
    pub sends_content: bool,
    pub len: Option<u64>,
    pub fields: Vec<String>,
    pub user_agent: Option<String>,
    pub follows: bool,
    pub takes_packed: bool,
    pub shows_progress: bool,
    pub is_verbose: bool,
    pub accepts_all: bool,
    pub authorities: Option<PathBuf>,
    pub connect_time: Option<Duration>,
    pub idle_time: Option<Duration>,
}

impl Request {
    fn new() -> Self {
        Self {
            method: "GET".into(),
            ..Self::default()
        }
    }
}

/// What is known after a transfer.
#[derive(Default)]
pub(crate) struct Answer {
    pub status: u32,
    pub url: Option<String>,
    pub address: Option<String>,
}

pub struct Easy2<H> {
    pub(crate) request: Request,
    pub(crate) handler: H,
    pub(crate) answer: Answer,
    pool: Arc<Pool>,
}

impl<H: Handler> Easy2<H> {
    pub fn new(handler: H) -> Self {
        Self {
            request: Request::new(),
            handler,
            answer: Answer::default(),
            pool: Arc::default(),
        }
    }

    pub fn perform(&mut self) -> Result<(), Error> {
        let pool = self.pool.clone();
        self.perform_with(&pool, &AtomicBool::new(false))
    }

    pub(crate) fn perform_with(
        &mut self,
        pool: &Pool,
        is_unwanted: &AtomicBool,
    ) -> Result<(), Error> {
        self.answer = Answer::default();
        transfer::run(
            &self.request,
            &mut self.handler,
            &mut self.answer,
            pool,
            is_unwanted,
        )
    }
}

impl<H> Easy2<H> {
    pub fn get_ref(&self) -> &H {
        &self.handler
    }

    pub fn get_mut(&mut self) -> &mut H {
        &mut self.handler
    }

    /// Forgets all that was set. Connections stay open.
    pub fn reset(&mut self) {
        self.request = Request::new();
    }

    pub fn response_code(&self) -> Result<u32, Error> {
        Ok(self.answer.status)
    }

    pub fn effective_url(&self) -> Result<Option<&str>, Error> {
        Ok(self.answer.url.as_deref())
    }

    pub fn primary_ip(&self) -> Result<Option<&str>, Error> {
        Ok(self.answer.address.as_deref())
    }

    fn method(&mut self, name: &str, sends_content: bool) -> Result<(), Error> {
        self.request.method = name.to_owned();
        self.request.is_custom = false;
        self.request.sends_content = sends_content;
        Ok(())
    }

    pub fn url(&mut self, url: &str) -> Result<(), Error> {
        self.request.url = url.to_owned();
        Ok(())
    }

    pub fn get(&mut self, _: bool) -> Result<(), Error> {
        self.method("GET", false)
    }

    pub fn nobody(&mut self, is_wanted: bool) -> Result<(), Error> {
        self.method(if is_wanted { "HEAD" } else { "GET" }, false)
    }

    pub fn post(&mut self, is_wanted: bool) -> Result<(), Error> {
        self.method(if is_wanted { "POST" } else { "GET" }, is_wanted)
    }

    pub fn put(&mut self, is_wanted: bool) -> Result<(), Error> {
        self.method(if is_wanted { "PUT" } else { "GET" }, is_wanted)
    }

    pub fn upload(&mut self, is_wanted: bool) -> Result<(), Error> {
        self.put(is_wanted)
    }

    pub fn custom_request(&mut self, method: &str) -> Result<(), Error> {
        self.request.method = method.to_owned();
        self.request.is_custom = true;
        Ok(())
    }

    pub fn post_field_size(&mut self, len: u64) -> Result<(), Error> {
        self.request.len = Some(len);
        Ok(())
    }

    pub fn in_filesize(&mut self, len: u64) -> Result<(), Error> {
        self.request.len = Some(len);
        Ok(())
    }

    pub fn http_headers(&mut self, fields: List) -> Result<(), Error> {
        self.request.fields = fields.0;
        Ok(())
    }

    pub fn useragent(&mut self, name: &str) -> Result<(), Error> {
        self.request.user_agent = Some(name.to_owned());
        Ok(())
    }

    /// Asks for packed content when the text is empty, which stands for all kinds that are known.
    pub fn accept_encoding(&mut self, kinds: &str) -> Result<(), Error> {
        self.request.takes_packed = kinds.is_empty() || kinds.contains("gzip");
        Ok(())
    }

    pub fn transfer_encoding(&mut self, _: bool) -> Result<(), Error> {
        Ok(())
    }

    pub fn follow_location(&mut self, is_wanted: bool) -> Result<(), Error> {
        self.request.follows = is_wanted;
        Ok(())
    }

    pub fn progress(&mut self, is_wanted: bool) -> Result<(), Error> {
        self.request.shows_progress = is_wanted;
        Ok(())
    }

    pub fn verbose(&mut self, is_wanted: bool) -> Result<(), Error> {
        self.request.is_verbose = is_wanted;
        Ok(())
    }

    pub fn connect_timeout(&mut self, time: Duration) -> Result<(), Error> {
        self.request.connect_time = Some(time).filter(|time| !time.is_zero());
        Ok(())
    }

    /// How long a transfer can be slower than the limit. Here it is how long nothing can arrive.
    pub fn low_speed_time(&mut self, time: Duration) -> Result<(), Error> {
        self.request.idle_time = Some(time).filter(|time| !time.is_zero());
        Ok(())
    }

    pub fn low_speed_limit(&mut self, _: u32) -> Result<(), Error> {
        Ok(())
    }

    pub fn tcp_keepalive(&mut self, _: bool) -> Result<(), Error> {
        Ok(())
    }

    pub fn pipewait(&mut self, _: bool) -> Result<(), Error> {
        Ok(())
    }

    /// Accepts all versions, because servers have to know 1.1.
    pub fn http_version(&mut self, _: HttpVersion) -> Result<(), Error> {
        Ok(())
    }

    pub fn cainfo<P: AsRef<Path>>(&mut self, path: P) -> Result<(), Error> {
        self.request.authorities = Some(path.as_ref().to_owned());
        Ok(())
    }

    pub fn ssl_verify_peer(&mut self, is_wanted: bool) -> Result<(), Error> {
        self.request.accepts_all = !is_wanted;
        Ok(())
    }

    /// Belongs to the check of the certificate here.
    pub fn ssl_verify_host(&mut self, _: bool) -> Result<(), Error> {
        Ok(())
    }

    pub fn ssl_options(&mut self, _: &SslOpt) -> Result<(), Error> {
        Ok(())
    }

    pub fn ssl_version(&mut self, version: SslVersion) -> Result<(), Error> {
        self.ssl_min_max_version(version, SslVersion::Default)
    }

    /// There are 1.2 and 1.3, and no way to leave out one of them.
    pub fn ssl_min_max_version(&mut self, min: SslVersion, max: SslVersion) -> Result<(), Error> {
        use SslVersion::{Default, Tlsv1, Tlsv13};
        if min != Tlsv13 && matches!(max, Default | Tlsv1 | Tlsv13) {
            return Ok(());
        }
        let text = "a server can choose TLS 1.2 or 1.3 here, and this cannot be changed";
        Err(Error::with(UNSUPPORTED, text))
    }

    pub fn proxy(&mut self, url: &str) -> Result<(), Error> {
        match url {
            "" => Ok(()),
            _ => Err(Error::with(NO_PROXY, "proxies are not supported")),
        }
    }

    pub fn proxy_type(&mut self, _: ProxyType) -> Result<(), Error> {
        Ok(())
    }

    pub fn proxy_auth(&mut self, _: &Auth) -> Result<(), Error> {
        Ok(())
    }

    pub fn proxy_username(&mut self, _: &str) -> Result<(), Error> {
        Ok(())
    }

    pub fn proxy_password(&mut self, _: &str) -> Result<(), Error> {
        Ok(())
    }

    pub fn proxy_cainfo(&mut self, _: &str) -> Result<(), Error> {
        Ok(())
    }

    pub fn noproxy(&mut self, _: &str) -> Result<(), Error> {
        Ok(())
    }
}

/// Takes no part in a transfer.
#[derive(Debug)]
pub struct Nobody;

impl Handler for Nobody {}

/// A request without a handler. Cargo only makes one to find out if it may use the network.
pub struct Easy(Easy2<Nobody>);

impl Easy {
    pub fn new() -> Self {
        Self(Easy2::new(Nobody))
    }

    pub fn debug_function<F>(&mut self, _: F) -> Result<(), Error>
    where
        F: FnMut(InfoType, &[u8]) + Send + 'static,
    {
        Ok(())
    }
}

impl Default for Easy {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Easy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Easy")
    }
}

impl Deref for Easy {
    type Target = Easy2<Nobody>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Easy {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
