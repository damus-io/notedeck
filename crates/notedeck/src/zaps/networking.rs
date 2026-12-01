use crate::{
    error::EndpointError,
    network::{is_public, public_url, HyperHttpClient},
    zaps::{
        cache::PayCache,
        invoice::{unix_now, ExpectedZapInvoice, VerifiedZapInvoice},
        ZapAddress, ZapTargetOwned,
    },
    ZapError,
};
use hyper::Uri;
use nostrdb::NoteBuilder;
use nostrdb_net::{NoteId, Pubkey};
use poll_promise::Promise;
use serde::{de::DeserializeOwned, Deserialize};
use tokio::task::JoinError;
use url::Url;

/// An invoice an LNURL callback returned for a zap, already checked against
/// the zap it was asked for (see [`VerifiedZapInvoice::verify`]).
pub struct FetchedInvoice {
    pub invoice: VerifiedZapInvoice,
    pub request_noteid: NoteId, // note id of kind 9734 request
}

pub struct FetchedInvoiceResponse {
    pub invoice: Result<FetchedInvoice, ZapError>,
    pub pay_entry: Option<PayEntry>,
}

pub type FetchingInvoice = Promise<Result<FetchedInvoiceResponse, JoinError>>;

/// How zaps reach LNURL servers.
///
/// An LNURL server is named by someone else's profile, and zap receipt
/// verification fetches from it with no click from the user, so a hostile
/// profile must not be able to point notedeck at this machine or its
/// network, or have it talk LNURL in cleartext where a man in the middle
/// could rewrite it. Every URL, the first and each redirect, is held to
/// LUD-01 and to public addresses:
///
/// - a clearnet host must be https and public as written ([`public_url`]),
///   and is connected to only at public addresses as its name resolves
///   ([`HyperHttpClient::with_addr_check`] with [`is_public`]);
/// - a `.onion` host may be http, and every redirect must stay on `.onion`.
///   Its address isn't checked: a transparent Tor proxy answers onion names
///   with private addresses, and without Tor they don't resolve at all.
///
/// Building one loads the TLS roots, so it is made once per fetch task, off
/// the UI thread.
pub(crate) struct LnurlHttp {
    clearnet: HyperHttpClient,
    onion: HyperHttpClient,
    clearnet_check: fn(&Uri) -> Result<(), String>,
    onion_check: fn(&Uri) -> Result<(), String>,
}

impl LnurlHttp {
    /// The client zaps use: the policy above.
    pub(crate) fn new() -> Self {
        Self {
            clearnet: HyperHttpClient::with_addr_check(is_public),
            onion: HyperHttpClient::new(),
            clearnet_check: clearnet_lnurl,
            onion_check: onion_lnurl,
        }
    }

    /// A client that fetches from any host over plain http, for tests
    /// talking to an LNURL server on localhost.
    #[cfg(test)]
    pub(crate) fn any_host() -> Self {
        Self {
            clearnet: HyperHttpClient::new(),
            onion: HyperHttpClient::new(),
            clearnet_check: |_| Ok(()),
            onion_check: |_| Ok(()),
        }
    }

    /// GET `url` and parse its 2xx JSON body as `T`.
    async fn get_json<T: DeserializeOwned>(&self, url: &Url) -> Result<T, ZapError> {
        let uri: Uri = url
            .as_str()
            .parse()
            .map_err(|e| ZapError::endpoint_error(format!("invalid url {url}: {e}")))?;
        let (client, check) = if uri.host().is_some_and(is_onion) {
            (&self.onion, &self.onion_check)
        } else {
            (&self.clearnet, &self.clearnet_check)
        };
        let response = client
            .req_guarded(url.as_str(), "application/json", check)
            .await
            .map_err(|e| ZapError::endpoint_error(e.with_causes()))?;
        if !(200..300).contains(&response.status_code) {
            return Err(ZapError::endpoint_error(format!(
                "bad http response: {}",
                response.status_code
            )));
        }
        serde_json::from_slice(&response.bytes).map_err(|e| ZapError::Serialization(e.to_string()))
    }
}

/// An LNURL URL on the clearnet must be https (LUD-01) and public.
fn clearnet_lnurl(uri: &Uri) -> Result<(), String> {
    if uri.scheme_str() != Some("https") {
        return Err(format!("LNURL must use https, not {uri}"));
    }
    public_url(uri)
}

/// An onion LNURL URL may be http or https, but must stay on `.onion`.
fn onion_lnurl(uri: &Uri) -> Result<(), String> {
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return Err(format!("LNURL must use http(s), not {uri}"));
    }
    if !uri.host().is_some_and(is_onion) {
        return Err(format!(
            "an onion LNURL can't redirect off .onion, to {uri}"
        ));
    }
    Ok(())
}

/// Fetch the LNURL-pay response (LUD-06) at `url`.
pub(crate) async fn fetch_pay_req_async(
    http: &LnurlHttp,
    url: &Url,
) -> Result<LNUrlPayResponseRaw, ZapError> {
    http.get_json(url).await
}

static HRP_LNURL: bech32::Hrp = bech32::Hrp::parse_unchecked("lnurl");

fn endpoint_url_to_lnurl(endpoint_url: &Url) -> Result<String, ZapError> {
    let url_str = endpoint_url.to_string();
    let data = url_str.as_bytes();

    bech32::encode::<bech32::Bech32>(HRP_LNURL, data).map_err(|e| ZapError::Bech(e.to_string()))
}

fn make_kind_9734<'a>(
    lnurl: &str,
    msats: u64,
    comment: &str,
    sender_nsec: &[u8; 32],
    relays: Vec<String>,
    target: ZapTargetOwned,
) -> nostrdb::Note<'a> {
    let mut builder = NoteBuilder::new().kind(9734);

    builder = builder.content(comment).start_tag().tag_str("relays");

    for relay in relays {
        builder = builder.tag_str(&relay)
    }

    builder = builder
        .start_tag()
        .tag_str("amount")
        .tag_str(&msats.to_string());

    builder = builder.start_tag().tag_str("lnurl").tag_str(lnurl);

    match target {
        ZapTargetOwned::Profile(pubkey) => {
            builder = builder.start_tag().tag_str("p").tag_str(&pubkey.hex());
        }

        ZapTargetOwned::Note(note_target) => {
            builder = builder
                .start_tag()
                .tag_str("p")
                .tag_str(&note_target.zap_recipient.hex());
            builder = builder
                .start_tag()
                .tag_str("e")
                .tag_str(&note_target.note_id.hex());
        }
    }

    builder.sign(sender_nsec).build().expect("note")
}

#[derive(Debug, Deserialize)]
pub struct LNUrlPayResponseRaw {
    #[allow(dead_code)]
    #[serde(rename = "allowsNostr")]
    allow_nostr: bool,

    #[allow(dead_code)]
    #[serde(rename = "nostrPubkey")]
    nostr_pubkey: String,

    #[serde(rename = "callback")]
    callback_url: String,

    #[allow(dead_code)]
    #[serde(rename = "minSendable")]
    min_sendable: u64,

    #[allow(dead_code)]
    #[serde(rename = "maxSendable")]
    max_sendable: u64,
}

impl From<LNUrlPayResponseRaw> for LNUrlPayResponse {
    fn from(value: LNUrlPayResponseRaw) -> Self {
        let nostr_pubkey =
            Pubkey::from_hex(&value.nostr_pubkey).map_err(|e| EndpointError(e.to_string()));

        let callback_url = Url::parse(&value.callback_url)
            .map_err(|e| EndpointError(format!("invalid callback url: {e}")));

        Self {
            allow_nostr: value.allow_nostr,
            nostr_pubkey,
            callback_url,
            min_sendable: value.min_sendable,
            max_sendable: value.max_sendable,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LNUrlPayResponse {
    pub allow_nostr: bool,
    pub nostr_pubkey: Result<Pubkey, EndpointError>,
    pub callback_url: Result<Url, EndpointError>,
    pub min_sendable: u64,
    pub max_sendable: u64,
}

#[derive(Clone, Debug)]
pub struct PayEntry {
    pub url: Url,
    pub response: LNUrlPayResponse,
}

#[derive(Debug, Deserialize)]
struct LNInvoice {
    #[serde(rename = "pr")]
    invoice: String,
}

/// The LNURL callback URL asking for a `msats` invoice for the zap request
/// `zap_request_json`. That JSON is sent as given, so the caller can hash the
/// very same string to check the invoice's description hash (NIP-57).
fn endpoint_query_for_invoice(
    endpoint_base_url: &Url,
    msats: u64,
    lnurl: &str,
    zap_request_json: &str,
) -> Url {
    let mut new_url = endpoint_base_url.clone();

    new_url
        .query_pairs_mut()
        .append_pair("amount", &msats.to_string())
        .append_pair("lnurl", lnurl)
        .append_pair("nostr", zap_request_json)
        .finish();

    new_url
}

pub fn fetch_invoice_promise(
    cache: &PayCache,
    zap_address: ZapAddress,
    msats: u64,
    sender_nsec: [u8; 32],
    target: ZapTargetOwned,
    relays: Vec<String>,
) -> Result<FetchingInvoice, ZapError> {
    let (url, lnurl) = match zap_address {
        ZapAddress::Lud16(lud16) => {
            let url = generate_endpoint_url(&lud16)?;
            let lnurl = endpoint_url_to_lnurl(&url)?;
            (url, lnurl)
        }
        ZapAddress::Lud06(lnurl) => (convert_lnurl_to_endpoint_url(&lnurl)?, lnurl),
    };

    match cache.get_response(&url) {
        Some(endpoint_resp) => {
            tracing::info!("Using existing endpoint response for {url}");
            let response = endpoint_resp.clone();
            Ok(Promise::spawn_async(tokio::spawn(async move {
                fetch_invoice_lnurl_async(
                    &LnurlHttp::new(),
                    &lnurl,
                    PayEntry { url, response },
                    msats,
                    &sender_nsec,
                    relays,
                    target,
                )
                .await
            })))
        }
        None => Ok(Promise::spawn_async(tokio::spawn(async move {
            tracing::info!("querying ln endpoint: {url}");
            let http = LnurlHttp::new();
            let pay_req = match fetch_pay_req_async(&http, &url).await {
                Ok(p) => PayEntry {
                    url,
                    response: p.into(),
                },
                Err(e) => {
                    return FetchedInvoiceResponse {
                        invoice: Err(e),
                        pay_entry: None,
                    }
                }
            };

            fetch_invoice_lnurl_async(&http, &lnurl, pay_req, msats, &sender_nsec, relays, target)
                .await
        }))),
    }
}

pub(crate) fn convert_lnurl_to_endpoint_url(lnurl: &str) -> Result<Url, ZapError> {
    let (_, data) = bech32::decode(lnurl).map_err(|e| ZapError::Bech(e.to_string()))?;

    let url_str =
        String::from_utf8(data).map_err(|e| ZapError::Bech(format!("string conversion: {e}")))?;

    Url::parse(&url_str)
        .map_err(|e| ZapError::endpoint_error(format!("endpoint url from lnurl is invalid: {e}")))
}

async fn fetch_invoice_lnurl_async(
    http: &LnurlHttp,
    lnurl: &str,
    pay_entry: PayEntry,
    msats: u64,
    sender_nsec: &[u8; 32],
    relays: Vec<String>,
    target: ZapTargetOwned,
) -> FetchedInvoiceResponse {
    if !pay_entry.response.allow_nostr {
        return FetchedInvoiceResponse {
            invoice: Err(ZapError::endpoint_error(
                "endpoint does not allow nostr".to_owned(),
            )),
            pay_entry: Some(pay_entry),
        };
    }

    if let Err(e) = &pay_entry.response.nostr_pubkey {
        return FetchedInvoiceResponse {
            invoice: Err(ZapError::EndpointError(e.clone())),
            pay_entry: Some(pay_entry),
        };
    };

    let min_sendable = pay_entry.response.min_sendable;
    if msats < min_sendable {
        return FetchedInvoiceResponse {
            invoice: Err(ZapError::endpoint_error(format!(
                "zap amount {msats} is less than minimum sendable: {min_sendable} (in msats)"
            ))),
            pay_entry: Some(pay_entry),
        };
    }

    let max_sendable = pay_entry.response.max_sendable;
    if msats > max_sendable {
        return FetchedInvoiceResponse {
            invoice: Err(ZapError::endpoint_error(format!(
                "zap amount {msats} is greater than maximum sendable: {max_sendable} (in msats)"
            ))),
            pay_entry: Some(pay_entry),
        };
    }

    let base_url = match &pay_entry.response.callback_url {
        Ok(url) => url.clone(),
        Err(error) => {
            return FetchedInvoiceResponse {
                invoice: Err(ZapError::EndpointError(error.clone())),
                pay_entry: None,
            };
        }
    };

    // The note isn't Send, so it must be gone before the fetch awaits.
    let (noteid, zap_request_json) = {
        let comment: &str = "";
        let note = make_kind_9734(lnurl, msats, comment, sender_nsec, relays, target);
        (NoteId::new(*note.id()), note.json())
    };
    let zap_request_json = match zap_request_json {
        Ok(json) => json,
        Err(e) => {
            return FetchedInvoiceResponse {
                invoice: Err(ZapError::Serialization(format!("failed note to json: {e}"))),
                pay_entry: Some(pay_entry),
            }
        }
    };
    let query = endpoint_query_for_invoice(&base_url, msats, lnurl, &zap_request_json);

    let expected = ExpectedZapInvoice {
        msats,
        zap_request_json: &zap_request_json,
    };
    let invoice = fetch_ln_invoice(http, &query).await.and_then(|r| {
        VerifiedZapInvoice::verify(&r.invoice, &expected, unix_now())
            .map_err(ZapError::InvoiceRejected)
    });
    FetchedInvoiceResponse {
        invoice: invoice.map(|invoice| FetchedInvoice {
            invoice,
            request_noteid: noteid,
        }),
        pay_entry: Some(pay_entry),
    }
}

/// Ask the LNURL callback at `req` for an invoice.
async fn fetch_ln_invoice(http: &LnurlHttp, req: &Url) -> Result<LNInvoice, ZapError> {
    http.get_json(req).await
}

/// Turn a lightning address (LUD-16 `user@domain`) into its LNURL-pay
/// endpoint, `https://domain/.well-known/lnurlp/user`, or `http` for a Tor
/// `.onion` domain (LUD-01: clearnet LNURL must be https).
///
/// The address comes from someone else's profile, so it is held to
/// LUD-16's shape rather than pasted into a URL: one `@`, a username of
/// letters, digits and `-_.+`, and a plain host name of two or more
/// labels. Anything that would add a port, userinfo, path, query or
/// fragment, or point somewhere other than `domain`, is refused. Only the
/// *last* label decides `.onion`, so `x.onion.evil.com` stays https.
pub(crate) fn generate_endpoint_url(lud16: &str) -> Result<Url, ZapError> {
    let (user, domain) = lud16
        .trim()
        .split_once('@')
        .ok_or_else(|| ZapError::InvalidLud16(format!("{lud16} has no '@'")))?;

    if user.is_empty() || !user.chars().all(is_lud16_username_char) {
        return Err(ZapError::InvalidLud16(format!(
            "{lud16}: the username may only hold letters, digits and -_.+"
        )));
    }

    if !is_host_name(domain) {
        return Err(ZapError::InvalidLud16(format!(
            "{lud16}: {domain} isn't a plain domain name"
        )));
    }

    let scheme = if is_onion(domain) { "http" } else { "https" };
    Url::parse(&format!("{scheme}://{domain}/.well-known/lnurlp/{user}"))
        .map_err(|e| ZapError::endpoint_error(e.to_string()))
}

/// Whether `c` may appear in a LUD-16 username (`a-z0-9-_.+`, any case).
fn is_lud16_username_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+')
}

/// Whether `domain` is a plain host name: two or more non-empty labels of
/// letters, digits and `-`, the last of them not a number. Letters may be
/// non-ASCII (an internationalised domain); URL delimiters such as
/// `/ ? # : @ \` are not letters. No top-level domain is numeric, so an
/// IPv4 address is refused too.
fn is_host_name(domain: &str) -> bool {
    let mut labels = 0;
    let mut last = "";
    for label in domain.split('.') {
        if label.is_empty() || !label.chars().all(|c| c.is_alphanumeric() || c == '-') {
            return false;
        }
        labels += 1;
        last = label;
    }
    labels >= 2 && !last.chars().all(|c| c.is_ascii_digit())
}

/// Whether `domain` is a Tor onion service: its last label is `onion`.
fn is_onion(domain: &str) -> bool {
    domain
        .rsplit('.')
        .next()
        .is_some_and(|tld| tld.eq_ignore_ascii_case("onion"))
}

#[cfg(test)]
mod tests {
    use nostrdb_net::{FullKeypair, NoteId};

    use crate::zaps::{
        cache::PayCache,
        networking::{
            convert_lnurl_to_endpoint_url, endpoint_url_to_lnurl, fetch_pay_req_async,
            generate_endpoint_url,
        },
    };

    use super::fetch_invoice_promise;

    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    use url::Url;

    use crate::zaps::invoice::{
        tests::{sha256_of, TestInvoice},
        unix_now, InvoiceRejection,
    };
    use crate::zaps::networking::{
        clearnet_lnurl, fetch_invoice_lnurl_async, onion_lnurl, LNUrlPayResponse, LnurlHttp,
        PayEntry,
    };
    use crate::ZapError;

    const MSATS: u64 = 21_000;

    /// An LNURL callback on localhost that answers one request with the
    /// invoice `make_pr` builds from the request's `amount` (msats) and
    /// `nostr` (zap request JSON) query parameters, as a server would.
    fn lnurl_callback(make_pr: impl FnOnce(u64, &str) -> String + Send + 'static) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut request_line = String::new();
            reader.read_line(&mut request_line).expect("request line");
            // Drain the headers.
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let path = request_line.split(' ').nth(1).expect("path");
            let url = Url::parse(&format!("http://{addr}{path}")).expect("url");
            let param = |name: &str| {
                url.query_pairs()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.into_owned())
                    .expect("param")
            };
            let msats: u64 = param("amount").parse().expect("amount");
            let pr = make_pr(msats, &param("nostr"));
            let body = serde_json::json!({ "pr": pr }).to_string();
            let mut stream = stream;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("write");
        });
        Url::parse(&format!("http://{addr}/callback")).expect("callback url")
    }

    /// Fetch a `MSATS` zap invoice from the local `callback` the way a zap
    /// does, with the localhost checks off.
    async fn zap_via(callback: Url) -> Result<super::FetchedInvoice, ZapError> {
        zap_via_with(&LnurlHttp::any_host(), callback).await
    }

    /// Fetch a `MSATS` zap invoice from `callback` through `http`.
    async fn zap_via_with(
        http: &LnurlHttp,
        callback: Url,
    ) -> Result<super::FetchedInvoice, ZapError> {
        let recipient = FullKeypair::generate();
        let response = LNUrlPayResponse {
            allow_nostr: true,
            nostr_pubkey: Ok(recipient.pubkey),
            callback_url: Ok(callback.clone()),
            min_sendable: 1,
            max_sendable: 100_000_000,
        };
        fetch_invoice_lnurl_async(
            http,
            "lnurl1test",
            PayEntry {
                url: callback,
                response,
            },
            MSATS,
            &FullKeypair::generate().secret_key.to_secret_bytes(),
            vec!["wss://relay.damus.io".to_owned()],
            crate::zaps::ZapTargetOwned::Note(crate::NoteZapTargetOwned {
                note_id: NoteId::new([1; 32]),
                zap_recipient: recipient.pubkey,
            }),
        )
        .await
        .invoice
    }

    /// An invoice built honestly from what the callback was sent.
    fn honest_invoice(msats: u64, zap_request: &str) -> String {
        TestInvoice {
            msats: Some(msats),
            description_hash: Some(sha256_of(zap_request)),
            issued: unix_now() - Duration::from_secs(1),
            ..Default::default()
        }
        .bolt11()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_invoice_committing_to_the_sent_zap_request_is_accepted() {
        // The server hashes the `nostr` parameter exactly as it arrived, so
        // this passes only if we hash the very string we sent.
        let fetched = zap_via(lnurl_callback(honest_invoice))
            .await
            .expect("the honest invoice is accepted");
        assert!(fetched.invoice.as_str().starts_with("lnbc"));
        assert!(fetched.invoice.commits_to_zap_request());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_padded_invoice_from_the_callback_is_refused() {
        let callback =
            lnurl_callback(|msats, zap_request| honest_invoice(msats * 1000, zap_request));
        match zap_via(callback).await {
            Err(ZapError::InvoiceRejected(InvoiceRejection::WrongAmount { expected, got })) => {
                assert_eq!((expected, got), (MSATS, MSATS * 1000));
            }
            other => panic!("expected a wrong-amount refusal, got {:?}", other.err()),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_invoice_for_another_zap_request_from_the_callback_is_flagged() {
        // Many servers re-serialise the zap request before hashing it, so a
        // right-amount invoice is paid, flagged as not committing to it.
        let callback = lnurl_callback(|msats, _| honest_invoice(msats, "some other request"));
        let fetched = zap_via(callback).await.expect("accepted");
        assert!(!fetched.invoice.commits_to_zap_request());
    }

    #[ignore] // don't run this test automatically since it sends real http
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_pay_req() {
        let lud16 = "jb55@sendsats.lol";

        let url = generate_endpoint_url(lud16);
        assert!(url.is_ok());

        let maybe_res = fetch_pay_req_async(&LnurlHttp::new(), &url.unwrap()).await;

        assert!(maybe_res.is_ok());

        let res = maybe_res.unwrap();

        assert!(res.allow_nostr);
        assert_eq!(
            res.nostr_pubkey,
            "9630f464cca6a5147aa8a35f0bcdd3ce485324e732fd39e09233b1d848238f31"
        );
        assert_eq!(res.callback_url, "https://sendsats.lol/@jb55");
        assert_eq!(res.min_sendable, 1);
        assert_eq!(res.max_sendable, 10000000000);
    }

    #[test]
    fn test_lnurl() {
        let lud16 = "jb55@sendsats.lol";

        let url = generate_endpoint_url(lud16);
        assert!(url.is_ok());

        let maybe_lnurl = endpoint_url_to_lnurl(&url.unwrap());
        assert!(maybe_lnurl.is_ok());

        let lnurl = maybe_lnurl.unwrap();
        assert_eq!(
            lnurl,
            "lnurl1dp68gurn8ghj7um9dej8xct5wvhxcmmv9uh8wetvdskkkmn0wahz7mrww4excup0df3r2dg3mj444"
        );
    }

    #[ignore] // don't run test automatically since it sends real http
    #[test]
    fn test_generate_invoice() {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create runtime");

        let kp = FullKeypair::generate();
        let cache = PayCache::default();
        let maybe_invoice = rt.block_on(async {
            fetch_invoice_promise(
                &cache,
                crate::zaps::ZapAddress::Lud16("jb55@sendsats.lol".to_owned()),
                1000,
                FullKeypair::generate().secret_key.to_secret_bytes(),
                crate::zaps::ZapTargetOwned::Note(crate::NoteZapTargetOwned {
                    note_id: NoteId::new([0; 32]),
                    zap_recipient: kp.pubkey,
                }),
                vec!["wss://relay.damus.io".to_owned()],
            )
            .map(|p| p.block_and_take())
        });

        assert!(maybe_invoice.is_ok());
        let inner = maybe_invoice.unwrap();
        assert!(inner.is_ok());
        let inner = inner.unwrap().invoice;
        assert!(inner.is_ok(), "{:?}", inner.as_ref().err());

        let inner = inner.unwrap();

        assert!(inner.invoice.as_str().starts_with("lnbc"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_zap_never_reaches_a_local_lnurl_callback() {
        // A pay response naming a callback on this machine (or in cleartext)
        // is refused before anything connects.
        let callback = lnurl_callback(honest_invoice);
        let err = zap_via_with(&LnurlHttp::new(), callback)
            .await
            .err()
            .expect("refused");
        let ZapError::EndpointError(reason) = err else {
            panic!("expected an endpoint error, got {err:?}");
        };
        assert!(reason.0.contains("https"), "{}", reason.0);
    }

    /// Whether `url` passes the check for its kind of host.
    fn lnurl_allowed(url: &str) -> bool {
        let uri: hyper::Uri = url.parse().expect(url);
        if uri.host().is_some_and(super::is_onion) {
            onion_lnurl(&uri).is_ok()
        } else {
            clearnet_lnurl(&uri).is_ok()
        }
    }

    #[test]
    fn lnurl_is_https_and_public_except_on_onion() {
        for ok in [
            "https://sendsats.lol/.well-known/lnurlp/jb55",
            "https://getalby.com/lnurlp/me/callback?amount=1",
            "http://pay.example.onion/.well-known/lnurlp/me",
            "https://pay.example.onion/cb",
        ] {
            assert!(lnurl_allowed(ok), "{ok}");
        }
        for refused in [
            "http://sendsats.lol/.well-known/lnurlp/jb55",
            "http://x.onion.evil.com/",
            "https://127.0.0.1/cb",
            "https://localhost/cb",
            "https://192.168.1.1/cb",
            "https://[::1]/cb",
            "https://169.254.169.254/latest/meta-data",
            "https://printer.local/cb",
            "ftp://example.com/cb",
        ] {
            assert!(!lnurl_allowed(refused), "{refused}");
        }
        // An onion server can't redirect a zap onto the clearnet.
        let off_onion: hyper::Uri = "http://example.com/".parse().unwrap();
        assert!(onion_lnurl(&off_onion).is_err());
    }

    #[test]
    fn only_a_final_onion_label_means_http() {
        let url = |lud16| generate_endpoint_url(lud16).expect(lud16).to_string();
        assert_eq!(
            url("jb55@sendsats.lol"),
            "https://sendsats.lol/.well-known/lnurlp/jb55"
        );
        assert_eq!(
            url("me@pay.example.onion"),
            "http://pay.example.onion/.well-known/lnurlp/me"
        );
        assert_eq!(url("me@x.ONION"), "http://x.onion/.well-known/lnurlp/me");
        // A clearnet domain with "onion" as its second label is clearnet,
        // and must not be fetched in cleartext.
        assert_eq!(
            url("me@x.onion.evil.com"),
            "https://x.onion.evil.com/.well-known/lnurlp/me"
        );
    }

    #[test]
    fn a_lightning_address_cannot_steer_the_url() {
        for lud16 in [
            "nouser",
            "@example.com",
            "me@",
            "me@localhost",
            "me@example..com",
            "me@example.com.",
            "a@b@example.com",
            "me@evil.com/x?",
            "me@evil.com#",
            "me@evil.com:8080",
            "me@evil.com\\@victim.com",
            "me@127.0.0.1:9735",
            "me@127.0.0.1",
            "me@192.168.1.1",
            "../../admin@example.com",
            "me?x=1@example.com",
            "me#@example.com",
            "m e@example.com",
        ] {
            assert!(
                generate_endpoint_url(lud16).is_err(),
                "{lud16} should be refused"
            );
        }
    }

    #[test]
    fn test_convert_lnurl() {
        let lnurl =
            "lnurl1dp68gurn8ghj7um9dej8xct5wvhxcmmv9uh8wetvdskkkmn0wahz7mrww4excup0df3r2dg3mj444";

        let maybe_url = convert_lnurl_to_endpoint_url(lnurl);
        println!("{:?}", maybe_url);
        assert!(maybe_url.is_ok());
    }

    #[ignore]
    #[test]
    fn test_generate_lnurl_invoice() {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create runtime");
        let lnurl =
            "lnurl1dp68gurn8ghj7um9dej8xct5wvhxcmmv9uh8wetvdskkkmn0wahz7mrww4excup0df3r2dg3mj444";
        let relay = "wss://relay.damus.io";

        let kp = FullKeypair::generate();

        let cache = PayCache::default();
        let maybe_invoice = rt.block_on(async {
            fetch_invoice_promise(
                &cache,
                crate::zaps::ZapAddress::Lud06(lnurl.to_owned()),
                1000,
                kp.secret_key.to_secret_bytes(),
                crate::zaps::ZapTargetOwned::Note(crate::NoteZapTargetOwned {
                    note_id: NoteId::new([0; 32]),
                    zap_recipient: kp.pubkey,
                }),
                [relay.to_owned()].to_vec(),
            )
            .map(|p| p.block_and_take())
        });

        assert!(maybe_invoice.is_ok());
        let inner = maybe_invoice.unwrap();
        assert!(inner.is_ok());
        let inner = inner.unwrap().invoice;
        assert!(inner.is_ok(), "{:?}", inner.as_ref().err());

        let inner = inner.unwrap();

        assert!(inner.invoice.as_str().starts_with("lnbc"));
    }
}
