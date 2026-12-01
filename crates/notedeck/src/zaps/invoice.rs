//! Checks the BOLT11 invoice an LNURL server hands back before notedeck pays it.
//!
//! A zap asks the recipient's LNURL server for an invoice and then pays that
//! invoice over NWC without asking the user again, so the invoice is the one
//! place a hostile or compromised server (or anyone between us and it) could
//! charge more than the zap is worth, or swap in an unrelated invoice. Nothing
//! here trusts the server: an invoice is paid only once it parses, carries a
//! valid signature, is on mainnet, asks for exactly the zap's amount, and has
//! not expired. [`VerifiedZapInvoice`] can only be made by passing those
//! checks, so a payment path that holds one has been through them.
//!
//! NIP-57's description hash (SHA-256 of the zap request) is checked too, but
//! a mismatch is only logged: about a third of the lightning address
//! providers surveyed (primal.net, minibits.cash, npub.cash, zeuspay.com,
//! wallet.yakihonne.com, sendsats.lol) re-serialise the zap request before
//! hashing it, so refusing on it would break zaps to them. The amount check
//! is what bounds the loss: an invoice that doesn't commit to the request can
//! cost at most the zap's own amount.

use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lightning_invoice::{Bolt11Invoice, Bolt11InvoiceDescriptionRef, Currency};
use sha2::{Digest, Sha256};

/// The only network a zap invoice may be on.
const ZAP_CURRENCY: Currency = Currency::Bitcoin;

/// Why notedeck refused to pay an invoice an LNURL server returned.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvoiceRejection {
    /// The `pr` string isn't a BOLT11 invoice, or its signature doesn't verify.
    #[error("it isn't a valid BOLT11 invoice ({0})")]
    Unparseable(String),

    /// The invoice is for another network than mainnet bitcoin.
    #[error("it is for {got:?}, not {expected:?}")]
    WrongNetwork {
        /// The network a zap must be paid on.
        expected: Currency,
        /// The network the invoice is for.
        got: Currency,
    },

    /// The invoice leaves the amount to the payer, so paying it could send
    /// anything at all.
    #[error("it has no amount, but the zap was for {expected} msats")]
    NoAmount {
        /// The zap's amount.
        expected: u64,
    },

    /// The invoice asks for a different amount than the zap.
    #[error("it asks for {got} msats, but the zap was for {expected} msats")]
    WrongAmount {
        /// The zap's amount.
        expected: u64,
        /// The amount the invoice asks for.
        got: u64,
    },

    /// The invoice's expiry has passed.
    #[error("it has expired")]
    Expired,
}

/// What a zap's invoice must match: the amount we asked the LNURL callback
/// for, and the kind 9734 zap request JSON exactly as sent in its `nostr`
/// parameter.
pub struct ExpectedZapInvoice<'a> {
    /// The zap amount, in millisatoshis.
    pub msats: u64,
    /// The zap request JSON, byte for byte as sent to the callback.
    pub zap_request_json: &'a str,
}

/// A BOLT11 invoice that passed [`VerifiedZapInvoice::verify`]. The only way
/// to make one is to verify it, so code that pays one can rely on the checks
/// having run.
#[derive(Debug, Clone)]
pub struct VerifiedZapInvoice {
    /// The invoice exactly as the server sent it, for handing to the wallet.
    bolt11: String,
    /// The parsed invoice, for re-checking it right before payment.
    invoice: Bolt11Invoice,
    /// Whether its description hash is SHA-256 of the zap request string we
    /// sent (NIP-57). Not required; see the module docs.
    commits_to_zap_request: bool,
}

impl VerifiedZapInvoice {
    /// Parse `pr` and check it against `expected` as of `now` (time since the
    /// Unix epoch): mainnet, exactly `expected.msats`, and unexpired. Whether
    /// its description hash is SHA-256 of `expected.zap_request_json` is
    /// recorded ([`Self::commits_to_zap_request`]) and logged, not required.
    pub fn verify(
        pr: &str,
        expected: &ExpectedZapInvoice<'_>,
        now: Duration,
    ) -> Result<Self, InvoiceRejection> {
        let invoice = Bolt11Invoice::from_str(pr.trim())
            .map_err(|e| InvoiceRejection::Unparseable(e.to_string()))?;

        check_payable(&invoice, expected.msats, now)?;

        let commits_to_zap_request = match invoice.description() {
            Bolt11InvoiceDescriptionRef::Hash(hash) => {
                let got: &[u8] = hash.0.as_ref();
                got == Sha256::digest(expected.zap_request_json.as_bytes()).as_slice()
            }
            Bolt11InvoiceDescriptionRef::Direct(_) => false,
        };
        if !commits_to_zap_request {
            tracing::warn!(
                "zap invoice's description hash isn't SHA-256 of the zap request we sent \
                 (NIP-57); paying it, as its amount matches"
            );
        }

        Ok(Self {
            bolt11: pr.trim().to_owned(),
            invoice,
            commits_to_zap_request,
        })
    }

    /// Check again, right before paying, that the invoice is for exactly
    /// `msats` on mainnet and hasn't expired as of `now` (time since the Unix
    /// epoch). Guards against the invoice being paired with another zap's
    /// amount, or sitting long enough to lapse, between fetch and payment.
    pub fn recheck(&self, msats: u64, now: Duration) -> Result<(), InvoiceRejection> {
        check_payable(&self.invoice, msats, now)
    }

    /// Whether the invoice's description hash is SHA-256 of the zap request
    /// string we sent, as NIP-57 asks. Many servers re-serialise the request
    /// first, so `false` is common and not a reason to refuse.
    pub fn commits_to_zap_request(&self) -> bool {
        self.commits_to_zap_request
    }

    /// The invoice as the server sent it, to hand to the wallet.
    pub fn as_str(&self) -> &str {
        &self.bolt11
    }
}

/// The checks that hold at payment time as well as at fetch time: network,
/// exact amount, and expiry.
fn check_payable(
    invoice: &Bolt11Invoice,
    msats: u64,
    now: Duration,
) -> Result<(), InvoiceRejection> {
    let currency = invoice.currency();
    if currency != ZAP_CURRENCY {
        return Err(InvoiceRejection::WrongNetwork {
            expected: ZAP_CURRENCY,
            got: currency,
        });
    }

    match invoice.amount_milli_satoshis() {
        None => return Err(InvoiceRejection::NoAmount { expected: msats }),
        Some(got) if got != msats => {
            return Err(InvoiceRejection::WrongAmount {
                expected: msats,
                got,
            })
        }
        Some(_) => {}
    }

    if invoice.would_expire(now) {
        return Err(InvoiceRejection::Expired);
    }

    Ok(())
}

/// The current time as a duration since the Unix epoch, for
/// [`VerifiedZapInvoice::verify`] and [`VerifiedZapInvoice::recheck`]. A clock
/// set before 1970 reads as the epoch, which makes no invoice look expired;
/// the wallet still refuses an expired invoice on its side.
pub fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// Signed BOLT11 invoices built to order, for the tests here and the zap
/// fetch tests in [`super::networking`].
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use bitcoin::hashes::{sha256, Hash};
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{InvoiceBuilder, PaymentSecret};

    const ZAP_REQUEST: &str = r#"{"id":"00","pubkey":"00","created_at":1,"kind":9734,"tags":[["amount","10000"]],"content":"","sig":"00"}"#;
    const MSATS: u64 = 10_000;
    /// When the test invoices are issued, as seconds since the Unix epoch.
    const ISSUED: u64 = 1_700_000_000;
    /// How long the test invoices are valid for.
    const EXPIRY: Duration = Duration::from_secs(600);

    /// What one test invoice is built with; [`Default`] is a correct zap
    /// invoice for [`ZAP_REQUEST`], and each test changes one field.
    pub(crate) struct TestInvoice {
        pub(crate) currency: Currency,
        pub(crate) msats: Option<u64>,
        /// The description hash; `None` puts a plain description instead.
        pub(crate) description_hash: Option<[u8; 32]>,
        /// When the invoice is issued, as time since the Unix epoch.
        pub(crate) issued: Duration,
    }

    /// SHA-256 of `s`, as a zap invoice's description hash commits to it.
    pub(crate) fn sha256_of(s: &str) -> [u8; 32] {
        sha256::Hash::hash(s.as_bytes()).to_byte_array()
    }

    impl Default for TestInvoice {
        fn default() -> Self {
            Self {
                currency: Currency::Bitcoin,
                msats: Some(MSATS),
                description_hash: Some(sha256_of(ZAP_REQUEST)),
                issued: Duration::from_secs(ISSUED),
            }
        }
    }

    impl TestInvoice {
        /// Build and sign the invoice, and answer its BOLT11 string.
        pub(crate) fn bolt11(self) -> String {
            let secp = Secp256k1::new();
            let key = SecretKey::from_slice(&[0x42; 32]).expect("key");
            let builder = InvoiceBuilder::new(self.currency)
                .payment_hash(sha256::Hash::hash(b"preimage"))
                .payment_secret(PaymentSecret([7; 32]))
                .duration_since_epoch(self.issued)
                .expiry_time(EXPIRY)
                .min_final_cltv_expiry_delta(144);
            let builder = match self.msats {
                Some(msats) => builder.amount_milli_satoshis(msats),
                None => builder,
            };
            let builder = match self.description_hash {
                Some(hash) => builder.description_hash(sha256::Hash::from_byte_array(hash)),
                None => builder.description("zap".to_owned()),
            };
            builder
                .build_signed(|msg| secp.sign_ecdsa_recoverable(msg, &key))
                .expect("invoice")
                .to_string()
        }
    }

    /// A moment inside the test invoices' validity.
    fn before_expiry() -> Duration {
        Duration::from_secs(ISSUED + 60)
    }

    fn expected() -> ExpectedZapInvoice<'static> {
        ExpectedZapInvoice {
            msats: MSATS,
            zap_request_json: ZAP_REQUEST,
        }
    }

    #[test]
    fn a_matching_invoice_is_accepted() {
        let pr = TestInvoice::default().bolt11();
        let verified =
            VerifiedZapInvoice::verify(&pr, &expected(), before_expiry()).expect("verified");
        assert_eq!(verified.as_str(), pr);
        assert!(verified.commits_to_zap_request());
        assert_eq!(verified.recheck(MSATS, before_expiry()), Ok(()));
    }

    #[test]
    fn an_invoice_for_more_than_the_zap_is_refused() {
        let pr = TestInvoice {
            msats: Some(MSATS * 1000),
            ..Default::default()
        }
        .bolt11();
        assert_eq!(
            VerifiedZapInvoice::verify(&pr, &expected(), before_expiry()).unwrap_err(),
            InvoiceRejection::WrongAmount {
                expected: MSATS,
                got: MSATS * 1000
            }
        );
    }

    #[test]
    fn an_invoice_for_less_than_the_zap_is_refused() {
        let pr = TestInvoice {
            msats: Some(MSATS - 1),
            ..Default::default()
        }
        .bolt11();
        assert!(matches!(
            VerifiedZapInvoice::verify(&pr, &expected(), before_expiry()),
            Err(InvoiceRejection::WrongAmount { .. })
        ));
    }

    #[test]
    fn an_amountless_invoice_is_refused() {
        let pr = TestInvoice {
            msats: None,
            ..Default::default()
        }
        .bolt11();
        assert_eq!(
            VerifiedZapInvoice::verify(&pr, &expected(), before_expiry()).unwrap_err(),
            InvoiceRejection::NoAmount { expected: MSATS }
        );
    }

    #[test]
    fn an_invoice_on_another_network_is_refused() {
        for currency in [
            Currency::BitcoinTestnet,
            Currency::Signet,
            Currency::Regtest,
        ] {
            let pr = TestInvoice {
                currency: currency.clone(),
                ..Default::default()
            }
            .bolt11();
            assert_eq!(
                VerifiedZapInvoice::verify(&pr, &expected(), before_expiry()).unwrap_err(),
                InvoiceRejection::WrongNetwork {
                    expected: Currency::Bitcoin,
                    got: currency
                }
            );
        }
    }

    #[test]
    fn an_expired_invoice_is_refused() {
        let pr = TestInvoice::default().bolt11();
        let after_expiry = Duration::from_secs(ISSUED) + EXPIRY + Duration::from_secs(1);
        assert_eq!(
            VerifiedZapInvoice::verify(&pr, &expected(), after_expiry).unwrap_err(),
            InvoiceRejection::Expired
        );
    }

    #[test]
    fn an_invoice_for_another_zap_request_is_paid_but_flagged() {
        let pr = TestInvoice {
            description_hash: Some([0xab; 32]),
            ..Default::default()
        }
        .bolt11();
        // Its amount matches, so it is paid; the mismatch is only flagged.
        let verified =
            VerifiedZapInvoice::verify(&pr, &expected(), before_expiry()).expect("accepted");
        assert!(!verified.commits_to_zap_request());
    }

    #[test]
    fn the_hash_must_cover_the_exact_zap_request_string() {
        // The same request with one byte of whitespace added is a different
        // request as far as NIP-57 is concerned.
        let pr = TestInvoice::default().bolt11();
        let reformatted = format!("{ZAP_REQUEST} ");
        let expected = ExpectedZapInvoice {
            msats: MSATS,
            zap_request_json: &reformatted,
        };
        let verified =
            VerifiedZapInvoice::verify(&pr, &expected, before_expiry()).expect("accepted");
        assert!(!verified.commits_to_zap_request());
    }

    #[test]
    fn an_invoice_with_a_plain_description_is_paid_but_flagged() {
        let pr = TestInvoice {
            description_hash: None,
            ..Default::default()
        }
        .bolt11();
        // Its amount matches, so it is paid; the mismatch is only flagged.
        let verified =
            VerifiedZapInvoice::verify(&pr, &expected(), before_expiry()).expect("accepted");
        assert!(!verified.commits_to_zap_request());
    }

    #[test]
    fn garbage_and_tampered_invoices_are_refused() {
        assert!(matches!(
            VerifiedZapInvoice::verify("not an invoice", &expected(), before_expiry()),
            Err(InvoiceRejection::Unparseable(_))
        ));

        // Flip one character in the data part: the checksum or the
        // signature no longer verifies.
        let mut pr = TestInvoice::default().bolt11().into_bytes();
        let i = pr.len() / 2;
        pr[i] = if pr[i] == b'q' { b'p' } else { b'q' };
        let pr = String::from_utf8(pr).expect("ascii");
        assert!(matches!(
            VerifiedZapInvoice::verify(&pr, &expected(), before_expiry()),
            Err(InvoiceRejection::Unparseable(_))
        ));
    }

    #[test]
    fn recheck_refuses_another_amount_and_a_lapsed_invoice() {
        let pr = TestInvoice::default().bolt11();
        let verified =
            VerifiedZapInvoice::verify(&pr, &expected(), before_expiry()).expect("verified");
        assert!(matches!(
            verified.recheck(MSATS + 1, before_expiry()),
            Err(InvoiceRejection::WrongAmount { .. })
        ));
        let after_expiry = Duration::from_secs(ISSUED) + EXPIRY + Duration::from_secs(1);
        assert_eq!(
            verified.recheck(MSATS, after_expiry),
            Err(InvoiceRejection::Expired)
        );
    }
}
