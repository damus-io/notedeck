use crate::{
    error::EndpointError,
    zaps::{
        cache::PayCache,
        invoice::{unix_now, ExpectedZapInvoice, VerifiedZapInvoice},
        ZapAddress, ZapTargetOwned,
    },
    ZapError,
};
use nostrdb::NoteBuilder;
use nostrdb_net::{NoteId, Pubkey};
use poll_promise::Promise;
use serde::Deserialize;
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

pub(crate) async fn fetch_pay_req_async(url: &Url) -> Result<LNUrlPayResponseRaw, ZapError> {
    let (sender, promise) = Promise::new();

    let on_done = move |response: Result<ehttp::Response, String>| {
        let handle = response.map_err(ZapError::endpoint_error).and_then(|resp| {
            if !resp.ok {
                return Err(ZapError::endpoint_error(format!(
                    "bad http response: {}",
                    resp.status_text
                )));
            }

            serde_json::from_slice(&resp.bytes).map_err(|e| ZapError::Serialization(e.to_string()))
        });

        sender.send(handle);
    };

    let request = ehttp::Request::get(url);
    ehttp::fetch(request, on_done);
    tokio::task::block_in_place(|| promise.block_and_take())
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
            let pay_req = match fetch_pay_req_async(&url).await {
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

            fetch_invoice_lnurl_async(&lnurl, pay_req, msats, &sender_nsec, relays, target).await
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
    let invoice = fetch_ln_invoice(&query).await.and_then(|r| {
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

async fn fetch_ln_invoice(req: &Url) -> Result<LNInvoice, ZapError> {
    let request = ehttp::Request::get(req);
    let (sender, promise) = Promise::new();
    let on_done = move |response: Result<ehttp::Response, String>| {
        let handle = response.map_err(ZapError::endpoint_error).and_then(|resp| {
            if !resp.ok {
                return Err(ZapError::endpoint_error(format!(
                    "invalid http response: {}",
                    resp.status_text
                )));
            }

            serde_json::from_slice(&resp.bytes).map_err(|e| ZapError::Serialization(e.to_string()))
        });

        sender.send(handle);
    };

    ehttp::fetch(request, on_done);

    tokio::task::block_in_place(|| promise.block_and_take())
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
    use crate::zaps::networking::{fetch_invoice_lnurl_async, LNUrlPayResponse, PayEntry};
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

    /// Fetch a `MSATS` zap invoice from `callback` the way a zap does.
    async fn zap_via(callback: Url) -> Result<super::FetchedInvoice, ZapError> {
        let recipient = FullKeypair::generate();
        let response = LNUrlPayResponse {
            allow_nostr: true,
            nostr_pubkey: Ok(recipient.pubkey),
            callback_url: Ok(callback.clone()),
            min_sendable: 1,
            max_sendable: 100_000_000,
        };
        fetch_invoice_lnurl_async(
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
    async fn an_invoice_for_another_zap_request_from_the_callback_is_refused() {
        let callback = lnurl_callback(|msats, _| honest_invoice(msats, "some other request"));
        assert!(matches!(
            zap_via(callback).await.err(),
            Some(ZapError::InvoiceRejected(
                InvoiceRejection::DescriptionHashMismatch
            ))
        ));
    }

    #[ignore] // don't run this test automatically since it sends real http
    #[tokio::test(flavor = "multi_thread")]
    async fn test_get_pay_req() {
        let lud16 = "jb55@sendsats.lol";

        let url = generate_endpoint_url(lud16);
        assert!(url.is_ok());

        let maybe_res = fetch_pay_req_async(&url.unwrap()).await;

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
        assert!(inner.is_ok());

        let inner = inner.unwrap();

        assert!(inner.invoice.as_str().starts_with("lnbc"));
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
        assert!(inner.is_ok());

        let inner = inner.unwrap();

        assert!(inner.invoice.as_str().starts_with("lnbc"));
    }
}
