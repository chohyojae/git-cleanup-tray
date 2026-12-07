// SPDX-License-Identifier: GPL-3.0-only

//! 프로토타입: `gix` fetch에 연결하는 `ureq` 기반 HTTP 백엔드.
//!
//! `gix-transport`는 HTTP 동작을 [`Http`] trait으로 분리해 두었고, 기본 제공 백엔드는 `curl`과
//! `reqwest`뿐이다. `curl`은 libcurl C 빌드가, `reqwest` blocking client는 내부 tokio runtime
//! thread가 필요해서, 동기 방식인 `ureq`로 trait을 직접 구현한다.
//!
//! `reqwest` 백엔드는 POST 본문을 스트리밍하려고 요청마다 worker thread와 pipe를 쓴다. 여기서는
//! fetch만 하므로 요청 본문(want/have 협상)이 메모리에 들어간다고 보고, 본문을 버퍼에 모았다가
//! 호출자가 응답 헤더를 처음 읽는 순간 요청을 보낸다. 그래서 추가 thread가 없다.
//!
//! 프로토타입이라 다음 설정은 아직 반영하지 않는다: `http.noProxy`, `http.sslCAInfo`,
//! `http.lowSpeedLimit`/`lowSpeedTime`, `http.sslVersion`, `http.version`, 프록시 인증.

use std::any::Any;
use std::cell::RefCell;
use std::io::{self, BufRead, Cursor, Read, Write};
use std::rc::Rc;
use std::time::Duration;

use gix_transport::client::AuthenticationRequired;
use gix_transport::client::blocking_io::http::options::FollowRedirects;
use gix_transport::client::blocking_io::http::{
    GetResponse, Http, Options, PostBodyDataKind, PostResponse,
};

/// 첫 요청이 따라갈 수 있는 최대 리다이렉트 횟수. Git이 쓰는 curl 기본값과 같다.
const MAX_REDIRECTS: usize = 50;

/// `http.connectTimeout`이 없을 때의 연결 제한 시간. `gix`의 `reqwest` 백엔드와 같은 값이다.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// `gix` fetch가 쓰는 HTTP 백엔드. 한 원격 연결 동안만 만들고 버린다.
#[derive(Default)]
pub struct UreqHttp {
    /// 요청 사이에 이어지는 상태. 지연 실행되는 응답 reader도 같이 참조한다.
    session: Rc<RefCell<Session>>,
}

/// 원격 연결 하나 동안 유지하는 상태.
#[derive(Default)]
struct Session {
    /// `gix`가 Git 설정에서 읽어 넘긴 HTTP 설정.
    options: Options,
    /// 설정으로 만든 HTTP client. 설정이 바뀌면 다시 만든다.
    agent: Option<ureq::Agent>,
    /// 리다이렉트를 따라간 뒤의 base URL. 이후 요청은 이 주소로 보낸다.
    redirected_base_url: Option<String>,
    /// 이미 보낸 요청 수. `http.followRedirects=initial`은 첫 요청만 리다이렉트를 따른다.
    requests_sent: usize,
}

/// 아직 보내지 않은 요청 하나. 헤더나 본문을 처음 읽을 때 보낸다.
struct Exchange {
    /// 요청 내용과 결과를 공유하는 원격 연결 상태.
    session: Rc<RefCell<Session>>,
    /// 호출자가 준 요청 URL.
    url: String,
    /// `url`에서 저장소 경로까지의 앞부분. 리다이렉트 뒤 주소를 바꿀 때 쓴다.
    base_url: String,
    /// `Name: value` 형태의 요청 헤더.
    headers: Vec<String>,
    /// POST 본문. GET이면 `None`.
    body: Option<Vec<u8>>,
    /// 요청을 보낸 결과. 보내기 전에는 `None`.
    outcome: Option<Outcome>,
}

/// 요청을 보낸 결과. 헤더와 본문 reader가 하나씩 가져간다.
enum Outcome {
    /// 성공 응답. 아직 가져가지 않은 부분만 `Some`이다.
    Received {
        /// `name:value\n` 줄로 이어 붙인 응답 헤더.
        headers: Option<Vec<u8>>,
        /// 응답 본문 reader.
        body: Option<Box<dyn Read>>,
    },
    /// 실패. 헤더를 읽을 때 한 번 돌려주고, 이후 읽기는 같은 종류의 오류를 낸다.
    Failed(Option<io::Error>, io::ErrorKind),
}

impl Exchange {
    /// 요청을 보내지 않았으면 지금 보낸다. 두 번째 호출부터는 아무것도 하지 않는다.
    fn ensure_sent(&mut self) {
        if self.outcome.is_none() {
            self.outcome = Some(match self.send() {
                Ok(outcome) => outcome,
                Err(error) => {
                    let kind = error.kind();
                    Outcome::Failed(Some(error), kind)
                }
            });
        }
    }

    /// 요청을 보내고 상태 코드를 `gix`가 기대하는 오류 종류로 바꾼다.
    ///
    /// `gix`는 401을 `PermissionDenied`(+[`AuthenticationRequired`])로 받아야 credential helper를
    /// 부르고 다시 요청한다. 다른 실패는 `Other`, 5xx는 재시도 가능한 `ConnectionAborted`로 넘긴다.
    fn send(&mut self) -> io::Result<Outcome> {
        let mut session = self.session.borrow_mut();
        let follow = match session.options.follow_redirects {
            FollowRedirects::All => true,
            FollowRedirects::Initial => session.requests_sent == 0,
            FollowRedirects::None => false,
        };
        session.requests_sent += 1;
        let agent = session.agent()?;
        let tail = self
            .url
            .strip_prefix(&self.base_url)
            .ok_or_else(|| io::Error::other("request URL does not start with its base URL"))?
            .to_owned();
        let mut url = match &session.redirected_base_url {
            Some(base) => format!("{base}{tail}"),
            None => self.url.clone(),
        };
        let has_extra_headers = !session.options.extra_headers.is_empty();
        let mut redirects = 0;
        let response = loop {
            let response = self.request(&agent, &url, &session.options.extra_headers)?;
            let status = response.status();
            if !status.is_redirection() || !follow {
                break response;
            }
            // Git과 같이, 사용자가 넣은 헤더(`http.extraHeader`)를 다른 주소로 보내지 않는다.
            if has_extra_headers {
                return Err(io::Error::other(
                    "refusing to follow redirect after request headers were configured",
                ));
            }
            redirects += 1;
            if redirects > MAX_REDIRECTS {
                return Err(io::Error::other("too many redirects"));
            }
            let location = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| io::Error::other("redirect without a usable Location header"))?;
            let next = resolve_location(&url, location)?;
            if !scheme_is_safe(&url, &next) {
                return Err(io::Error::other(format!(
                    "refusing to follow insecure redirect to {next}"
                )));
            }
            // 다른 서버로 넘어가면 저장소 경로 뒤쪽(tail)이 같을 때만 따른다.
            if authority(&url) != authority(&next) && !next.ends_with(&tail) {
                return Err(io::Error::other(format!(
                    "redirect url {next:?} does not end with expected request suffix {tail:?}"
                )));
            }
            url = next;
        };
        if redirects > 0 {
            let base = url.strip_suffix(&tail).ok_or_else(|| {
                io::Error::other(format!("redirect url {url:?} does not end with {tail:?}"))
            })?;
            session.redirected_base_url = Some(base.to_owned());
        }
        drop(session);

        let status = response.status();
        if status == ureq::http::StatusCode::UNAUTHORIZED {
            let www_authenticate = response
                .headers()
                .get_all("www-authenticate")
                .iter()
                .map(|value| value.as_bytes().into())
                .collect();
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                AuthenticationRequired { www_authenticate },
            ));
        }
        if !status.is_success() {
            let kind =
                if status.is_server_error() && status != ureq::http::StatusCode::NOT_IMPLEMENTED {
                    io::ErrorKind::ConnectionAborted
                } else {
                    io::ErrorKind::Other
                };
            return Err(io::Error::new(
                kind,
                format!("Received HTTP status {}", status.as_str()),
            ));
        }

        let mut headers = Vec::with_capacity(512);
        for (name, value) in response.headers() {
            headers.extend_from_slice(name.as_str().as_bytes());
            headers.push(b':');
            headers.extend_from_slice(value.as_bytes());
            headers.push(b'\n');
        }
        let body: Box<dyn Read> = Box::new(response.into_body().into_reader());
        Ok(Outcome::Received {
            headers: Some(headers),
            body: Some(body),
        })
    }

    /// 요청 하나를 그대로 보낸다. 리다이렉트는 따르지 않고 응답을 돌려준다.
    fn request(
        &self,
        agent: &ureq::Agent,
        url: &str,
        extra_headers: &[String],
    ) -> io::Result<ureq::http::Response<ureq::Body>> {
        let lines = self.headers.iter().chain(extra_headers);
        // GET과 POST는 `ureq`에서 builder 타입이 달라 헤더 넣는 코드를 공유할 수 없다.
        let result = if let Some(body) = &self.body {
            let mut request = agent.post(url);
            for (name, value) in lines.filter_map(|line| split_header(line)) {
                request = request.header(name, value);
            }
            request.send(&body[..])
        } else {
            let mut request = agent.get(url);
            for (name, value) in lines.filter_map(|line| split_header(line)) {
                request = request.header(name, value);
            }
            request.call()
        };
        result.map_err(into_io_error)
    }
}

impl Session {
    /// 현재 설정으로 만든 client를 돌려준다. 없으면 만든다.
    ///
    /// 상태 코드를 오류로 바꾸지 않고(401 처리를 직접 해야 한다) 리다이렉트도 직접 따른다.
    /// TLS는 OS 인증서 저장소를 쓰는 native-tls로 처리해 사설 인증서를 그대로 신뢰한다.
    fn agent(&mut self) -> io::Result<ureq::Agent> {
        if let Some(agent) = &self.agent {
            return Ok(agent.clone());
        }
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .disable_verification(!self.options.ssl_verify)
            .build();
        let mut config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(
                self.options
                    .connect_timeout
                    .unwrap_or(DEFAULT_CONNECT_TIMEOUT),
            ))
            .tls_config(tls);
        if let Some(user_agent) = &self.options.user_agent {
            config = config.user_agent(user_agent.as_str());
        }
        // `http.proxy`가 비어 있으면 프록시를 끈다. 설정이 없으면 환경 변수·Windows 시스템 설정을 쓴다.
        match self.options.proxy.as_deref() {
            Some("") => config = config.proxy(None),
            Some(proxy) => {
                config = config.proxy(Some(ureq::Proxy::new(proxy).map_err(into_io_error)?));
            }
            None => {}
        }
        let agent = ureq::Agent::new_with_config(config.build());
        self.agent = Some(agent.clone());
        Ok(agent)
    }
}

impl Http for UreqHttp {
    type Headers = Headers;
    type ResponseBody = ResponseBody;
    type PostBody = PostBody;

    /// GET 요청을 준비한다. 실제 전송은 헤더를 처음 읽을 때 한다.
    fn get(
        &mut self,
        url: &str,
        base_url: &str,
        headers: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> gix::Result<GetResponse<Self::Headers, Self::ResponseBody>> {
        let exchange = self.exchange(url, base_url, headers, None);
        Ok(GetResponse {
            headers: Headers::new(Rc::clone(&exchange)),
            body: ResponseBody::new(exchange),
        })
    }

    /// POST 요청을 준비한다. 본문은 `post_body`에 모았다가 헤더를 처음 읽을 때 보낸다.
    fn post(
        &mut self,
        url: &str,
        base_url: &str,
        headers: impl IntoIterator<Item = impl AsRef<str>>,
        _body: PostBodyDataKind,
    ) -> gix::Result<PostResponse<Self::Headers, Self::ResponseBody, Self::PostBody>> {
        let exchange = self.exchange(url, base_url, headers, Some(Vec::with_capacity(512)));
        Ok(PostResponse {
            post_body: PostBody {
                exchange: Rc::clone(&exchange),
            },
            headers: Headers::new(Rc::clone(&exchange)),
            body: ResponseBody::new(exchange),
        })
    }

    /// `gix`가 Git 설정에서 만든 [`Options`]를 받는다. 다른 타입은 무시한다.
    fn configure(&mut self, config: &dyn Any) -> gix::Result {
        if let Some(options) = config.downcast_ref::<Options>() {
            let mut session = self.session.borrow_mut();
            session.options = options.clone();
            session.agent = None;
        }
        Ok(())
    }

    /// 리다이렉트를 따라간 뒤의 base URL.
    fn redirected_base_url(&self) -> Option<String> {
        self.session.borrow().redirected_base_url.clone()
    }
}

impl UreqHttp {
    /// 요청 하나를 만든다. 헤더 줄은 그대로 복사해 둔다.
    fn exchange(
        &self,
        url: &str,
        base_url: &str,
        headers: impl IntoIterator<Item = impl AsRef<str>>,
        body: Option<Vec<u8>>,
    ) -> Rc<RefCell<Exchange>> {
        Rc::new(RefCell::new(Exchange {
            session: Rc::clone(&self.session),
            url: url.to_owned(),
            base_url: base_url.to_owned(),
            headers: headers
                .into_iter()
                .map(|line| line.as_ref().to_owned())
                .collect(),
            body,
            outcome: None,
        }))
    }
}

/// POST 본문을 모으는 writer.
pub struct PostBody {
    /// 본문을 쌓을 요청.
    exchange: Rc<RefCell<Exchange>>,
}

impl Write for PostBody {
    /// 본문 버퍼에 이어 붙인다. 요청을 이미 보냈으면 본문을 바꿀 수 없으므로 오류다.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut exchange = self.exchange.borrow_mut();
        if exchange.outcome.is_some() {
            return Err(io::Error::other("request was already sent"));
        }
        exchange
            .body
            .as_mut()
            .ok_or_else(|| io::Error::other("GET request has no body"))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    /// 버퍼에만 쓰므로 할 일이 없다.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 응답 헤더 reader. 처음 읽을 때 요청을 보낸다.
pub struct Headers {
    /// 아직 보내지 않았을 수 있는 요청.
    exchange: Rc<RefCell<Exchange>>,
    /// 가져온 헤더 바이트. 처음 읽기 전에는 `None`.
    data: Option<Cursor<Vec<u8>>>,
}

impl Headers {
    /// 요청에 연결된 헤더 reader를 만든다.
    fn new(exchange: Rc<RefCell<Exchange>>) -> Self {
        Self {
            exchange,
            data: None,
        }
    }

    /// 요청을 보내고 헤더를 가져온다. 실패하면 그 오류를 돌려준다.
    fn load(&mut self) -> io::Result<&mut Cursor<Vec<u8>>> {
        if self.data.is_none() {
            let mut exchange = self.exchange.borrow_mut();
            exchange.ensure_sent();
            let headers = match &mut exchange.outcome {
                Some(Outcome::Received { headers, .. }) => headers.take().unwrap_or_default(),
                Some(Outcome::Failed(error, kind)) => {
                    return Err(error.take().unwrap_or_else(|| io::Error::from(*kind)));
                }
                None => return Err(io::Error::other("request was not sent")),
            };
            self.data = Some(Cursor::new(headers));
        }
        self.data
            .as_mut()
            .ok_or_else(|| io::Error::other("response headers are missing"))
    }
}

impl Read for Headers {
    /// 헤더 바이트를 읽는다.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.load()?.read(buf)
    }
}

impl BufRead for Headers {
    /// 헤더 바이트 버퍼를 돌려준다.
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.load()?.fill_buf()
    }

    /// 읽은 만큼 넘긴다. 아직 가져오지 않았으면 넘길 것도 없다.
    fn consume(&mut self, amount: usize) {
        if let Some(data) = &mut self.data {
            data.consume(amount);
        }
    }
}

/// 응답 본문 reader. 처음 읽을 때 요청을 보내고 본문 reader를 가져온다.
pub struct ResponseBody {
    /// 아직 보내지 않았을 수 있는 요청.
    exchange: Rc<RefCell<Exchange>>,
    /// 가져온 본문 reader. 처음 읽기 전에는 `None`.
    reader: Option<io::BufReader<Box<dyn Read>>>,
}

impl ResponseBody {
    /// 요청에 연결된 본문 reader를 만든다.
    fn new(exchange: Rc<RefCell<Exchange>>) -> Self {
        Self {
            exchange,
            reader: None,
        }
    }

    /// 요청을 보내고 본문 reader를 가져온다. 실패한 요청이면 오류를 돌려준다.
    fn load(&mut self) -> io::Result<&mut io::BufReader<Box<dyn Read>>> {
        if self.reader.is_none() {
            let mut exchange = self.exchange.borrow_mut();
            exchange.ensure_sent();
            let body = match &mut exchange.outcome {
                Some(Outcome::Received { body, .. }) => body
                    .take()
                    .ok_or_else(|| io::Error::other("response body was already taken"))?,
                Some(Outcome::Failed(error, kind)) => {
                    return Err(error.take().unwrap_or_else(|| io::Error::from(*kind)));
                }
                None => return Err(io::Error::other("request was not sent")),
            };
            self.reader = Some(io::BufReader::with_capacity(64 * 1024, body));
        }
        self.reader
            .as_mut()
            .ok_or_else(|| io::Error::other("response body is missing"))
    }
}

impl Read for ResponseBody {
    /// 본문 바이트를 읽는다.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.load()?.read(buf)
    }
}

impl BufRead for ResponseBody {
    /// 본문 버퍼를 돌려준다.
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.load()?.fill_buf()
    }

    /// 읽은 만큼 넘긴다.
    fn consume(&mut self, amount: usize) {
        if let Some(reader) = &mut self.reader {
            reader.consume(amount);
        }
    }
}

/// `Name: value` 헤더 줄을 이름과 값으로 나눈다. 형식이 틀린 줄은 버린다 (`gix` 기본 백엔드와 같음).
fn split_header(line: &str) -> Option<(&str, &str)> {
    let (name, value) = line.split_once(':')?;
    let name = name.trim();
    (!name.is_empty()).then(|| (name, value.trim()))
}

/// `ureq` 오류를 `io::Error`로 바꾼다. 원래 오류는 source로 남긴다.
fn into_io_error(error: ureq::Error) -> io::Error {
    match error {
        ureq::Error::Io(error) => error,
        ureq::Error::Timeout(_) => io::Error::new(io::ErrorKind::TimedOut, error),
        ureq::Error::ConnectionFailed | ureq::Error::HostNotFound => {
            io::Error::new(io::ErrorKind::ConnectionRefused, error)
        }
        other => io::Error::other(other),
    }
}

/// `Location` 값을 절대 URL로 바꾼다. 절대 URL과 `/`로 시작하는 경로만 받는다.
fn resolve_location(current: &str, location: &str) -> io::Result<String> {
    if location.contains("://") {
        return Ok(location.to_owned());
    }
    if location.starts_with('/') && !location.starts_with("//") {
        let (scheme, rest) = current
            .split_once("://")
            .ok_or_else(|| io::Error::other("current URL has no scheme"))?;
        let host = rest.split('/').next().unwrap_or(rest);
        return Ok(format!("{scheme}://{host}{location}"));
    }
    Err(io::Error::other(format!(
        "unsupported redirect location {location:?}"
    )))
}

/// URL의 scheme. 없으면 빈 문자열.
fn scheme(url: &str) -> &str {
    url.split_once("://").map_or("", |(scheme, _)| scheme)
}

/// URL의 `host[:port]` 부분 (scheme 포함). 비교용이라 소문자로 바꾸지 않는다.
fn authority(url: &str) -> (&str, &str) {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    (scheme(url), rest.split('/').next().unwrap_or(rest))
}

/// 리다이렉트로 보안이 약해지지 않는지 본다. http→https는 허용, https→http와 다른 scheme은 거부한다.
fn scheme_is_safe(from: &str, to: &str) -> bool {
    matches!((scheme(from), scheme(to)), (_, "https") | ("http", "http"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 헤더 줄 분리는 앞뒤 공백을 지우고, 이름이 없거나 `:`가 없는 줄은 버린다.
    #[test]
    fn split_header_trims_and_rejects_malformed_lines() {
        assert_eq!(
            split_header("Git-Protocol: version=2"),
            Some(("Git-Protocol", "version=2"))
        );
        assert_eq!(split_header("Accept:  */* "), Some(("Accept", "*/*")));
        assert_eq!(split_header("no colon"), None);
        assert_eq!(split_header(": value"), None);
    }

    /// 상대 경로 리다이렉트는 현재 서버 기준으로 바꾸고, 그 밖의 상대 형식은 거부한다.
    #[test]
    fn resolve_location_handles_absolute_and_root_relative() {
        assert_eq!(
            resolve_location(
                "https://a.example/x/info/refs",
                "https://b.example/y/info/refs"
            )
            .ok(),
            Some(String::from("https://b.example/y/info/refs"))
        );
        assert_eq!(
            resolve_location("https://a.example:8443/x/info/refs", "/y/info/refs").ok(),
            Some(String::from("https://a.example:8443/y/info/refs"))
        );
        assert!(resolve_location("https://a.example/x", "y/info/refs").is_err());
    }

    /// https에서 http로 내려가는 리다이렉트는 거부한다.
    #[test]
    fn insecure_redirects_are_rejected() {
        assert!(scheme_is_safe("http://a/x", "https://a/x"));
        assert!(scheme_is_safe("https://a/x", "https://b/x"));
        assert!(!scheme_is_safe("https://a/x", "http://a/x"));
        assert!(!scheme_is_safe("https://a/x", "file:///x"));
    }
}
