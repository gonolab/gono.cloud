//! Outgoing mail: the one-time codes that bind an email address to an account and reset a
//! forgotten web login password, and the notices that follow such changes (`[smtp]`).
//!
//! - [`Mailer`] is what the pages use: one plain-text message to one address. [`SmtpMailer`]
//!   sends it through the configured mail server with lettre (rustls with ring, the webpki roots,
//!   the security `smtp.security` asks for, and timeouts, so a slow server cannot hold a request
//!   or a task for long); tests use [`MemoryMailer`], which keeps the messages.
//! - [`AppState::mailer`](crate::app::AppState) exists only while `smtp.enabled`; without it the
//!   pages offer nothing that needs mail.
//! - Messages are plain text in the language of the request that triggered them ([`Lang`]),
//!   composed here from the strings of [`crate::i18n`]. A message carries no secret but the
//!   one-time code it exists for, and neither codes nor message texts are ever logged.

use std::{fmt, future::Future, pin::Pin, time::Duration};

use anyhow::Context as _;
use gono_server_core::{config::SmtpConfig, config::SmtpSecurity, secret};
use lettre::{
    AsyncSmtpTransport, AsyncTransport as _, Message, Tokio1Executor,
    message::{Mailbox, header::ContentType},
    transport::smtp::{
        authentication::Credentials,
        client::{Tls, TlsParameters},
        extension::ClientId,
    },
};
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use crate::i18n::{Lang, fill};

/// How long one SMTP command (the connection included) may take.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

/// How long sending one message may take in all.
const SEND_TIMEOUT: Duration = Duration::from_secs(60);

/// Why a message was not sent. The text is for the log: it never holds the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailError(pub String);

impl fmt::Display for MailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What [`Mailer::send`] returns.
pub type Sending<'a> = Pin<Box<dyn Future<Output = Result<(), MailError>> + Send + 'a>>;

/// Sends plain-text mail.
pub trait Mailer: Send + Sync + fmt::Debug {
    /// Sends `text` with `subject` to the address `to` (normalized, see
    /// `gono_server_core::email::normalize_address`).
    fn send<'a>(&'a self, to: &'a str, subject: &'a str, text: &'a str) -> Sending<'a>;
}

/// [`Mailer`] through the SMTP server of `[smtp]`.
pub struct SmtpMailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
    /// The domain of the `Message-ID`s: the sender's, as mail servers expect.
    domain: String,
    /// For the log.
    server: String,
}

impl fmt::Debug for SmtpMailer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The transport holds the password; only say where mail goes.
        f.debug_struct("SmtpMailer")
            .field("server", &self.server)
            .field("from", &self.from.email.to_string())
            .finish_non_exhaustive()
    }
}

/// Reads the password of `smtp.password_file`: its first line, without the line break.
fn read_password(path: &std::path::Path) -> anyhow::Result<SecretString> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("read smtp.password_file {}", path.display()))?;
    Ok(SecretString::from(
        content.lines().next().unwrap_or_default().to_owned(),
    ))
}

impl SmtpMailer {
    /// The mailer of `config` (validated, enabled). Reads the password file now, so that a
    /// missing one stops the start. The EHLO greeting names the host of `base_url`, this
    /// server's public name.
    pub fn new(config: &SmtpConfig, base_url: &Url) -> anyhow::Result<Self> {
        let host = config.host.as_deref().context("smtp.host is not set")?;
        let from = config.from.as_deref().context("smtp.from is not set")?;
        let parsed = gono_server_core::email::parse_mailbox(from)
            .map_err(|message| anyhow::anyhow!("smtp.from {from:?} {message}"))?;
        let address = parsed
            .address
            .parse()
            .with_context(|| format!("smtp.from {from:?} is not an address lettre accepts"))?;
        let from = Mailbox::new(parsed.name, address);
        let tls = |host: &str| {
            TlsParameters::new(host.to_owned())
                .with_context(|| format!("set up TLS for smtp.host {host}"))
        };
        let tls = match config.security {
            SmtpSecurity::Tls => Tls::Wrapper(tls(host)?),
            // Required, not opportunistic: a server that does not offer STARTTLS is refused
            // before anything is sent.
            SmtpSecurity::Starttls => Tls::Required(tls(host)?),
            // Validation allows this for a loopback host only.
            SmtpSecurity::None => Tls::None,
        };
        let mut builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
            .port(config.port)
            .tls(tls)
            .timeout(Some(COMMAND_TIMEOUT));
        if let Some(name) = base_url.host_str().filter(|name| name.contains('.')) {
            builder = builder.hello_name(ClientId::Domain(name.to_owned()));
        }
        if let (Some(username), Some(file)) = (&config.username, &config.password_file) {
            let password = read_password(file)?;
            builder = builder.credentials(Credentials::new(
                username.clone(),
                password.expose_secret().to_owned(),
            ));
        }
        Ok(Self {
            transport: builder.build(),
            domain: from.email.domain().to_owned(),
            from,
            server: format!("{host}:{} ({})", config.port, config.security.as_str()),
        })
    }

    /// Where mail goes, for the log: `host:port (security)`.
    pub fn server(&self) -> &str {
        &self.server
    }

    async fn deliver(&self, to: &str, subject: &str, text: &str) -> Result<(), MailError> {
        let to: lettre::Address = to
            .parse()
            .map_err(|err| MailError(format!("not an address: {err}")))?;
        let message = Message::builder()
            .from(self.from.clone())
            .to(Mailbox::new(None, to))
            .subject(subject)
            .message_id(Some(format!(
                "<{}@{}>",
                secret::random_token(32).expose_secret(),
                self.domain
            )))
            .header(ContentType::TEXT_PLAIN)
            .body(text.to_owned())
            .map_err(|err| MailError(format!("cannot build the message: {err}")))?;
        match tokio::time::timeout(SEND_TIMEOUT, self.transport.send(message)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => Err(MailError(format!(
                "{} refused or failed: {err}",
                self.server
            ))),
            Err(_) => Err(MailError(format!(
                "{} did not answer within {} seconds",
                self.server,
                SEND_TIMEOUT.as_secs()
            ))),
        }
    }
}

impl Mailer for SmtpMailer {
    fn send<'a>(&'a self, to: &'a str, subject: &'a str, text: &'a str) -> Sending<'a> {
        Box::pin(self.deliver(to, subject, text))
    }
}

/// A message as composed: subject and text.
#[derive(Clone, PartialEq, Eq)]
pub struct Composed {
    /// The subject line.
    pub subject: String,
    /// The plain text.
    pub text: String,
}

impl fmt::Debug for Composed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The text may hold a code.
        f.debug_struct("Composed")
            .field("subject", &self.subject)
            .finish_non_exhaustive()
    }
}

/// `scheme://host[:port]` of `base_url`, how the messages name this server.
fn origin(base_url: &Url) -> String {
    base_url.origin().ascii_serialization()
}

/// The code that binds the address it is sent to. It does not name the account: the address is
/// not proven yet, and a typo must not tell a stranger who has an account here.
pub fn bind_code(lang: Lang, base_url: &Url, code: &str) -> Composed {
    let t = lang.t();
    Composed {
        subject: t.mail_bind_subject.to_owned(),
        text: fill(t.mail_bind_text, &[&origin(base_url), code]),
    }
}

/// A code that signs in with the address it is sent to, or signs up with it
/// ([`crate::code_sign_in`]). It names no account: whether one has the address is found out
/// when the code is entered.
pub fn sign_in_code(lang: Lang, base_url: &Url, code: &str) -> Composed {
    let t = lang.t();
    Composed {
        subject: t.mail_code_subject.to_owned(),
        text: fill(t.mail_code_text, &[&origin(base_url), code]),
    }
}

/// The code that resets the password of `username`, sent to its address.
pub fn reset_code(lang: Lang, base_url: &Url, username: &str, code: &str) -> Composed {
    let t = lang.t();
    let origin = origin(base_url);
    Composed {
        subject: t.mail_reset_subject.to_owned(),
        text: fill(t.mail_reset_text, &[username, &origin, code, &origin]),
    }
}

/// The notice that the password of `username` was reset.
pub fn password_reset(lang: Lang, base_url: &Url, username: &str) -> Composed {
    let t = lang.t();
    Composed {
        subject: t.mail_reset_done_subject.to_owned(),
        text: fill(t.mail_reset_done_text, &[username, &origin(base_url)]),
    }
}

/// The notice to an address that `username` replaced with another one. The new address is not
/// named: whoever reads the old one need not learn it.
pub fn address_replaced(lang: Lang, base_url: &Url, username: &str) -> Composed {
    let t = lang.t();
    Composed {
        subject: t.mail_replaced_subject.to_owned(),
        text: fill(t.mail_replaced_text, &[username, &origin(base_url)]),
    }
}

/// The notice to an address that was removed from `username`.
pub fn address_removed(lang: Lang, base_url: &Url, username: &str) -> Composed {
    let t = lang.t();
    Composed {
        subject: t.mail_removed_subject.to_owned(),
        text: fill(t.mail_removed_text, &[username, &origin(base_url)]),
    }
}

/// The notice to the address of `username` that an identity of `provider` (`label`, its
/// address or login) was bound to the account automatically, because the provider verified this
/// address (`plan/third-party-sign-in-design.md`, 3.3). It carries no link that signs in.
pub fn identity_bound(
    lang: Lang,
    base_url: &Url,
    username: &str,
    provider: &str,
    label: &str,
) -> Composed {
    let t = lang.t();
    Composed {
        subject: t.mail_identity_subject.to_owned(),
        text: fill(
            t.mail_identity_text,
            &[provider, label, username, &origin(base_url)],
        ),
    }
}

/// What a reminder of [`subscription_ending`] tells of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// A subscription ends.
    Subscription,
    /// A free trial ends.
    Trial,
    /// The update period of a perpetual licence ends; the licence stays.
    Updates,
}

impl Ending {
    /// What ends for `due`.
    pub fn of(due: &gono_server_core::sales::Due) -> Self {
        if due.trial {
            Self::Trial
        } else if due.perpetual {
            Self::Updates
        } else {
            Self::Subscription
        }
    }
}

/// The reminder that the subscription of `username` to `product` ends at `paid_until`
/// ([`gono_server_core::sales::REMIND_SECS`] before it), with the link to its purchase page;
/// a free trial's end and the end of a perpetual licence's updates (`ending`) are told as
/// such. The server keeps no language per account, so the message is in Chinese and in
/// English; the end is given in `utc_offset` (seconds east of UTC,
/// `[products.<slug>.sale] utc_offset`).
pub fn subscription_ending(
    base_url: &Url,
    username: &str,
    product: &gono_server_core::products::Product,
    paid_until: i64,
    utc_offset: i64,
    ending: Ending,
) -> Composed {
    let origin = origin(base_url);
    let link = format!(
        "{}/account/purchase/{}",
        base_url.as_str().trim_end_matches('/'),
        product.slug
    );
    let part = |lang: Lang| {
        let t = lang.t();
        let name = product.name(lang == Lang::Zh);
        let end = crate::files::view::zoned(lang, paid_until, utc_offset);
        let (subject, text) = match ending {
            Ending::Trial => (t.mail_trial_ending_subject, t.mail_trial_ending_text),
            Ending::Updates => (t.mail_updates_ending_subject, t.mail_updates_ending_text),
            Ending::Subscription => (t.mail_ending_subject, t.mail_ending_text),
        };
        (
            fill(subject, &[name]),
            fill(text, &[name, username, &origin, &end, &link]),
        )
    };
    let (zh_subject, zh_text) = part(Lang::Zh);
    let (en_subject, en_text) = part(Lang::En);
    Composed {
        subject: format!("{zh_subject} / {en_subject}"),
        text: format!("{zh_text}\n----\n\n{en_text}"),
    }
}

/// The link to the account page, where an account sees what it stores and its quota.
fn account_link(base_url: &Url) -> String {
    format!("{}/account/", base_url.as_str().trim_end_matches('/'))
}

/// One message in Chinese and in English: the server keeps no language per account.
fn bilingual(part: impl Fn(Lang) -> (String, String)) -> Composed {
    let (zh_subject, zh_text) = part(Lang::Zh);
    let (en_subject, en_text) = part(Lang::En);
    Composed {
        subject: format!("{zh_subject} / {en_subject}"),
        text: format!("{zh_text}\n----\n\n{en_text}"),
    }
}

/// The notice of a grace period ([`gono_server_core::quota::review`]): the account is over its
/// quota, or its file services ended (D18) or are no longer paid for (metered usage), so it may only read and delete until it fits, and
/// what is beyond its quota may be deleted once the grace period ends. Every notice of the
/// period says the same, with what the account stores now; the end is given in `utc_offset`.
pub fn quota_notice(
    base_url: &Url,
    notice: &gono_server_core::quota::Notice,
    utc_offset: i64,
) -> Composed {
    use gono_server_core::quota::Reason;

    let origin = origin(base_url);
    let link = account_link(base_url);
    let used = crate::admin::format_bytes(notice.room.used);
    let quota = crate::admin::format_bytes(notice.room.limit.unwrap_or(0));
    bilingual(|lang| {
        let t = lang.t();
        let end = crate::files::view::zoned(lang, notice.grace.ends_at, utc_offset);
        match notice.grace.reason {
            Reason::Quota => (
                t.mail_quota_subject.to_owned(),
                fill(
                    t.mail_quota_text,
                    &[&notice.username, &origin, &used, &quota, &end, &link],
                ),
            ),
            Reason::Service => (
                t.mail_service_subject.to_owned(),
                fill(
                    t.mail_service_text,
                    &[&notice.username, &origin, &used, &end, &link],
                ),
            ),
            Reason::Unfunded => (
                t.mail_unfunded_subject.to_owned(),
                fill(
                    t.mail_unfunded_text,
                    &[&notice.username, &origin, &used, &end, &link],
                ),
            ),
        }
    })
}

/// The notice that `gono-cloud quota cleanup` deleted `files` files and `uploads` unfinished
/// uploads (`bytes` in all) of `username`.
pub fn quota_cleaned(
    base_url: &Url,
    username: &str,
    files: usize,
    uploads: usize,
    bytes: u64,
) -> Composed {
    let origin = origin(base_url);
    let link = account_link(base_url);
    let (files, uploads) = (files.to_string(), uploads.to_string());
    let bytes = crate::admin::format_bytes(bytes);
    bilingual(|lang| {
        let t = lang.t();
        (
            t.mail_cleaned_subject.to_owned(),
            fill(
                t.mail_cleaned_text,
                &[username, &origin, &files, &uploads, &bytes, &link],
            ),
        )
    })
}

/// The notice that the deletion of `username`, due after its cooling-off period, is postponed
/// to `until` (in `utc_offset`, seconds east of UTC) because of `blockers` (D19).
pub fn deletion_postponed(
    base_url: &Url,
    username: &str,
    blockers: &[gono_server_core::deletion::Blocker],
    until: i64,
    utc_offset: i64,
) -> Composed {
    use gono_server_core::deletion::Blocker;

    let origin = origin(base_url);
    let link = format!("{}/login", base_url.as_str().trim_end_matches('/'));
    bilingual(|lang| {
        let t = lang.t();
        let reasons: Vec<String> = blockers
            .iter()
            .map(|blocker| match blocker {
                Blocker::UnpaidBill {
                    number,
                    amount,
                    currency,
                } => fill(
                    t.mail_postponed_bill,
                    &[
                        number,
                        &crate::files::account::purchase::money(*amount, currency),
                    ],
                ),
                Blocker::PaysForOrganization { name } => {
                    fill(t.mail_postponed_organization, &[name])
                }
                _ => String::new(),
            })
            .filter(|line| !line.is_empty())
            .collect();
        let until = crate::files::view::zoned(lang, until, utc_offset);
        (
            t.mail_postponed_subject.to_owned(),
            fill(
                t.mail_postponed_text,
                &[username, &origin, &reasons.join("\n"), &until, &link],
            ),
        )
    })
}

/// The notice that the seat of `notice` ended for a reason other than its member leaving
/// ([`gono_server_core::organizations::seat_notices`], D41): what it gave ends, its files wait
/// for a grace period, and how to get the product again. The end is given in `utc_offset`.
pub fn seat_ended(
    base_url: &Url,
    products: &gono_server_core::products::Products,
    notice: &gono_server_core::organizations::SeatNotice,
    utc_offset: i64,
) -> Composed {
    use gono_server_core::organizations::SeatEnd;

    let origin = origin(base_url);
    let link = format!(
        "{}/account/products",
        base_url.as_str().trim_end_matches('/')
    );
    let period = &notice.period;
    bilingual(|lang| {
        let t = lang.t();
        let product = products.name(&period.product, lang == Lang::Zh);
        let when = crate::files::view::zoned(lang, notice.ended_at, utc_offset);
        let why = match notice.end {
            SeatEnd::TakenBack | SeatEnd::Left => t.mail_seat_taken_back,
            SeatEnd::Removed => t.mail_seat_removed,
            SeatEnd::Reduced => t.mail_seat_reduced,
            SeatEnd::Lapsed => t.mail_seat_lapsed,
            SeatEnd::Dissolved => t.mail_seat_dissolved,
        };
        (
            fill(t.mail_seat_subject, &[&product]),
            fill(
                t.mail_seat_text,
                &[
                    &product,
                    &period.org_name,
                    &period.username,
                    &origin,
                    &when,
                    why,
                    &product,
                    &link,
                ],
            ),
        )
    })
}

/// What the mails of an auto-renewal of `username` to `product` share: the account, the
/// product, the end of the time paid (in `utc_offset`, seconds east of UTC) and the link to
/// the product's purchase page, where auto-renewal is managed (the Organization tab for an
/// `organization`'s, whose payer `username` is).
pub struct Renewal<'a> {
    pub base_url: &'a Url,
    pub username: &'a str,
    pub product: &'a gono_server_core::products::Product,
    pub paid_until: i64,
    pub utc_offset: i64,
    pub organization: bool,
}

impl Renewal<'_> {
    /// A message in Chinese and English: `subject` filled with the product's name, `text`
    /// with the name, the account, the server, then what `rest` gives in that language.
    fn compose(
        &self,
        subject: fn(&crate::i18n::Text) -> &'static str,
        text: fn(&crate::i18n::Text) -> &'static str,
        rest: impl Fn(Lang, &str, &str) -> Vec<String>,
    ) -> Composed {
        let origin = origin(self.base_url);
        let base = self.base_url.as_str().trim_end_matches('/');
        let link = if self.organization {
            format!("{base}/account/organization")
        } else {
            format!("{base}/account/purchase/{}", self.product.slug)
        };
        let part = |lang: Lang| {
            let t = lang.t();
            let name = self.product.name(lang == Lang::Zh);
            let end = crate::files::view::zoned(lang, self.paid_until, self.utc_offset);
            let mut values = vec![name.to_owned(), self.username.to_owned(), origin.clone()];
            values.extend(rest(lang, &end, &link));
            let values: Vec<&str> = values.iter().map(String::as_str).collect();
            (fill(subject(t), &[name]), fill(text(t), &values))
        };
        let (zh_subject, zh_text) = part(Lang::Zh);
        let (en_subject, en_text) = part(Lang::En);
        Composed {
            subject: format!("{zh_subject} / {en_subject}"),
            text: format!("{zh_text}\n----\n\n{en_text}"),
        }
    }

    /// The reminder that the subscription renews automatically at its end: `price` is charged
    /// through the channel `channel` names in each language.
    pub fn renewing(&self, price: &str, channel: impl Fn(Lang) -> String) -> Composed {
        self.compose(
            |t| t.mail_renewing_subject,
            |t| t.mail_renewing_text,
            |lang, end, link| {
                vec![
                    end.to_owned(),
                    price.to_owned(),
                    channel(lang),
                    link.to_owned(),
                ]
            },
        )
    }

    /// The request to accept a higher price (D28): nothing is charged until the account does.
    pub fn price_consent(&self, old: &str, new: &str) -> Composed {
        self.compose(
            |t| t.mail_price_subject,
            |t| t.mail_price_text,
            |_, end, link| {
                vec![
                    old.to_owned(),
                    new.to_owned(),
                    link.to_owned(),
                    end.to_owned(),
                ]
            },
        )
    }

    /// The notice that an upgrade moved auto-renewal to the higher plan (D50): `plans` names
    /// the plan before and the new one in each language, `price` is what a period of the new
    /// plan is charged; with `new_price` that is higher than the consented `price`, and nothing
    /// is charged until the account accepts it (D28).
    pub fn upgraded(
        &self,
        plans: impl Fn(Lang) -> (String, String),
        price: &str,
        new_price: Option<&str>,
    ) -> Composed {
        match new_price {
            None => self.compose(
                |t| t.mail_plan_moved_subject,
                |t| t.mail_plan_moved_text,
                |lang, _, link| {
                    let (from, to) = plans(lang);
                    vec![from, to, price.to_owned(), link.to_owned()]
                },
            ),
            Some(new_price) => self.compose(
                |t| t.mail_plan_consent_subject,
                |t| t.mail_plan_consent_text,
                |lang, end, link| {
                    let (from, to) = plans(lang);
                    vec![
                        from,
                        to,
                        price.to_owned(),
                        new_price.to_owned(),
                        link.to_owned(),
                        end.to_owned(),
                    ]
                },
            ),
        }
    }

    /// The notice that a full refund of the upgrade moved auto-renewal back from the upgrade's
    /// plan to the plan before, at `price` (`plans` names both in each language).
    pub fn moved_back(&self, plans: impl Fn(Lang) -> (String, String), price: &str) -> Composed {
        self.compose(
            |t| t.mail_plan_back_subject,
            |t| t.mail_plan_back_text,
            |lang, _, link| {
                let (from, to) = plans(lang);
                vec![from, to, price.to_owned(), link.to_owned()]
            },
        )
    }

    /// The notice that a renewal charge failed, for `reason` (the channel's), and is tried
    /// again.
    pub fn charge_failed(&self, reason: &str) -> Composed {
        self.compose(
            |t| t.mail_charge_failed_subject,
            |t| t.mail_charge_failed_text,
            |_, end, link| vec![reason.to_owned(), end.to_owned(), link.to_owned()],
        )
    }

    /// The notice that auto-renewal ended, for the reason `why` says in each language.
    pub fn ended(&self, why: fn(&crate::i18n::Text) -> &'static str) -> Composed {
        self.compose(
            |t| t.mail_renew_ended_subject,
            |t| t.mail_renew_ended_text,
            |lang, end, link| vec![why(lang.t()).to_owned(), end.to_owned(), link.to_owned()],
        )
    }
}

/// The link to the billing page, where an account sees its credits and bills.
fn billing_link(base_url: &Url, product: &str) -> String {
    format!(
        "{}/account/billing?product={product}",
        base_url.as_str().trim_end_matches('/')
    )
}

/// The name of `product` when several products have meters: each is paid for on its own
/// (D45), so a notice says whose credits or bill it is about, in its subject and its text.
fn metered_name(
    products: &gono_server_core::products::Products,
    product: &str,
    lang: Lang,
) -> Option<String> {
    products
        .metered()
        .nth(1)
        .map(|_| products.name(product, lang == Lang::Zh))
}

/// `subject`, naming `product` when several products have meters ([`metered_name`]).
fn subject_of(
    subject: String,
    products: &gono_server_core::products::Products,
    product: &str,
    lang: Lang,
) -> String {
    match (metered_name(products, product, lang), lang) {
        (None, _) => subject,
        (Some(name), Lang::Zh) => format!("{subject}（{name}）"),
        (Some(name), Lang::En) => format!("{subject} ({name})"),
    }
}

/// `text`, opening with the product it is about when several products have meters
/// ([`metered_name`]).
fn text_of(
    text: String,
    products: &gono_server_core::products::Products,
    product: &str,
    lang: Lang,
) -> String {
    match metered_name(products, product, lang) {
        None => text,
        Some(name) => format!("{}{text}", fill(lang.t().mail_metered_about, &[&name])),
    }
}

/// The notice that `username`'s prepaid credits ran low, or that its metered services fell to
/// their free tier ([`gono_server_core::credits`]); `balance` and `cap` as people read them.
pub fn credits_notice(
    base_url: &Url,
    username: &str,
    (products, product): (&gono_server_core::products::Products, &str),
    notice: &gono_server_core::credits::Notice,
    balance: &str,
    cap: &str,
) -> Composed {
    use gono_server_core::credits::{Limit, Notice};

    let origin = origin(base_url);
    let link = billing_link(base_url, product);
    bilingual(|lang| {
        let t = lang.t();
        let subject = |subject: &str| subject_of(subject.to_owned(), products, product, lang);
        let text = |text: String| text_of(text, products, product, lang);
        match notice {
            Notice::Low => (
                subject(t.mail_credits_low_subject),
                text(fill(
                    t.mail_credits_low_text,
                    &[username, &origin, balance, &link],
                )),
            ),
            Notice::Limited(limit) => {
                let why = match limit {
                    Limit::Credits => fill(t.mail_limited_credits, &[balance]),
                    Limit::Cap => fill(t.mail_limited_cap, &[cap]),
                    Limit::Overdue => t.mail_limited_overdue.to_owned(),
                };
                (
                    subject(t.mail_limited_subject),
                    text(fill(t.mail_limited_text, &[username, &origin, &why, &link])),
                )
            }
        }
    })
}

/// A notice of `bill` of `username` ([`gono_server_core::bills`]): issued, due soon or
/// overdue; its amount as people read it, times in the time zone of the bill's product. It
/// ends with `note` in each language, if it gives one: how the bill is collected through
/// automatic payment (D42).
pub fn bill_notice(
    base_url: &Url,
    username: &str,
    products: &gono_server_core::products::Products,
    bill: &gono_server_core::bills::Bill,
    notice: gono_server_core::bills::Notice,
    amount: &str,
    note: impl Fn(Lang) -> Option<String>,
) -> Composed {
    use gono_server_core::bills::Notice;

    let utc_offset = products
        .find(&bill.product)
        .map_or(0, gono_server_core::metering::offset_of);
    let origin = origin(base_url);
    let link = billing_link(base_url, &bill.product);
    bilingual(|lang| {
        let t = lang.t();
        let subject = |subject: String| subject_of(subject, products, &bill.product, lang);
        let zoned = |at: i64| crate::files::view::zoned(lang, at, utc_offset);
        let due = zoned(bill.due_at.unwrap_or(bill.period_end));
        let (subject, text) = match notice {
            Notice::Issued => (
                subject(fill(t.mail_bill_issued_subject, &[&bill.number, amount])),
                fill(
                    t.mail_bill_issued_text,
                    &[
                        username,
                        &origin,
                        amount,
                        &zoned(bill.period_start),
                        &zoned(bill.period_end),
                        &due,
                        &link,
                    ],
                ),
            ),
            Notice::Due => (
                subject(fill(t.mail_bill_due_subject, &[&bill.number])),
                fill(
                    t.mail_bill_due_text,
                    &[username, &origin, &bill.number, amount, &due, &link],
                ),
            ),
            Notice::Overdue => (
                subject(fill(t.mail_bill_overdue_subject, &[&bill.number])),
                fill(
                    t.mail_bill_overdue_text,
                    &[username, &origin, &bill.number, amount, &due, &link],
                ),
            ),
        };
        let text = text_of(text, products, &bill.product, lang);
        match note(lang) {
            Some(note) => (subject, format!("{text}\n{note}\n")),
            None => (subject, text),
        }
    })
}

/// The mails about the automatic payment of the bills of a product with meters (`product`) of
/// `username`'s account, or of the organization it pays for (D42). With several products with
/// meters, the subjects name the product (D45).
pub struct Autopay<'a> {
    pub base_url: &'a Url,
    pub username: &'a str,
    pub products: &'a gono_server_core::products::Products,
    pub product: &'a str,
    /// The bills are an organization's: the links go to the organization tab.
    pub organization: bool,
    /// The channel's name in Chinese and in English.
    pub channel_zh: &'a str,
    pub channel_en: &'a str,
    pub utc_offset: i64,
}

impl Autopay<'_> {
    fn link(&self) -> String {
        if self.organization {
            let base = self.base_url.as_str().trim_end_matches('/');
            format!("{base}/account/organization")
        } else {
            billing_link(self.base_url, self.product)
        }
    }

    fn subject(&self, subject: String, lang: Lang) -> String {
        subject_of(subject, self.products, self.product, lang)
    }

    fn text(&self, text: String, lang: Lang) -> String {
        text_of(text, self.products, self.product, lang)
    }

    fn channel(&self, lang: Lang) -> &str {
        match lang {
            Lang::Zh => self.channel_zh,
            Lang::En => self.channel_en,
        }
    }

    /// The notice that charging bill `number` of `amount` failed, for `reason` (the
    /// channel's): it is not charged again and is to be paid on its page before `due`.
    pub fn collection_failed(
        &self,
        number: &str,
        amount: &str,
        reason: &str,
        due: i64,
    ) -> Composed {
        let origin = origin(self.base_url);
        let link = self.link();
        bilingual(|lang| {
            let t = lang.t();
            let due = crate::files::view::zoned(lang, due, self.utc_offset);
            (
                self.subject(fill(t.mail_autopay_failed_subject, &[number]), lang),
                self.text(
                    fill(
                        t.mail_autopay_failed_text,
                        &[
                            self.username,
                            &origin,
                            number,
                            amount,
                            self.channel(lang),
                            reason,
                            &due,
                            &link,
                        ],
                    ),
                    lang,
                ),
            )
        })
    }

    /// The notice that automatic payment ended, for the reason `why` says in each language.
    pub fn ended(&self, why: fn(&crate::i18n::Text) -> &'static str) -> Composed {
        let origin = origin(self.base_url);
        let link = self.link();
        bilingual(|lang| {
            let t = lang.t();
            (
                self.subject(t.mail_autopay_ended_subject.to_owned(), lang),
                self.text(
                    fill(
                        t.mail_autopay_ended_text,
                        &[self.username, &origin, self.channel(lang), why(t), &link],
                    ),
                    lang,
                ),
            )
        })
    }
}

/// Sends `message` to `to` on a task of its own, so that the request does not wait for the mail
/// server (and its time does not depend on whether a message was sent at all). Failures are
/// logged with `what`.
pub fn send_later(
    mailer: &std::sync::Arc<dyn Mailer>,
    to: String,
    message: Composed,
    what: &'static str,
) {
    let mailer = mailer.clone();
    tokio::spawn(async move {
        if let Err(err) = mailer.send(&to, &message.subject, &message.text).await {
            tracing::warn!(error = %err, "cannot send the mail of {what}");
        }
    });
}

/// A [`Mailer`] that keeps what it is given, for tests.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct MemoryMailer {
    sent: std::sync::Mutex<Vec<Sent>>,
    /// Refuse every message.
    failing: std::sync::atomic::AtomicBool,
}

/// A message [`MemoryMailer`] was given.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub to: String,
    pub subject: String,
    pub text: String,
}

#[cfg(test)]
impl Sent {
    /// The first run of six digits in the text: the code of a code mail.
    pub fn code(&self) -> String {
        let bytes = self.text.as_bytes();
        (0..bytes.len().saturating_sub(5))
            .find(|&start| {
                bytes[start..start + 6].iter().all(u8::is_ascii_digit)
                    && !bytes.get(start + 6).is_some_and(u8::is_ascii_digit)
                    && (start == 0 || !bytes[start - 1].is_ascii_digit())
            })
            .map(|start| self.text[start..start + 6].to_owned())
            .unwrap_or_else(|| panic!("no code in {:?}", self.text))
    }
}

#[cfg(test)]
impl MemoryMailer {
    /// Every message so far.
    pub fn sent(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }

    /// Waits until `count` messages were given (mail sent on tasks of its own arrives a little
    /// later), and returns them all.
    pub async fn wait_for(&self, count: usize) -> Vec<Sent> {
        for _ in 0..500 {
            let sent = self.sent();
            if sent.len() >= count {
                return sent;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{count} messages expected, got {:?}", self.sent());
    }

    /// Makes every message fail (`true`) or succeed again.
    pub fn fail(&self, failing: bool) {
        self.failing
            .store(failing, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
impl Mailer for MemoryMailer {
    fn send<'a>(&'a self, to: &'a str, subject: &'a str, text: &'a str) -> Sending<'a> {
        Box::pin(async move {
            if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(MailError("refused by the test".to_owned()));
            }
            self.sent.lock().unwrap().push(Sent {
                to: to.to_owned(),
                subject: subject.to_owned(),
                text: text.to_owned(),
            });
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::{
        io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
        net::TcpListener,
    };

    use super::*;

    /// A minimal SMTP server on 127.0.0.1 that accepts one message and keeps the commands and
    /// the data it was sent.
    async fn smtp_sink() -> (u16, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let seen = lines.clone();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            write.write_all(b"220 sink ESMTP\r\n").await.unwrap();
            let mut in_data = false;
            loop {
                let mut line = String::new();
                if read.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let line = line.trim_end_matches(['\r', '\n']).to_owned();
                seen.lock().unwrap().push(line.clone());
                if in_data {
                    if line == "." {
                        in_data = false;
                        write.write_all(b"250 queued\r\n").await.unwrap();
                    }
                    continue;
                }
                let verb = line
                    .split(' ')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                let reply: &[u8] = match verb.as_str() {
                    "EHLO" => b"250-sink\r\n250 8BITMIME\r\n",
                    "MAIL" | "RCPT" | "RSET" | "NOOP" => b"250 ok\r\n",
                    "DATA" => {
                        in_data = true;
                        b"354 go on\r\n"
                    }
                    "QUIT" => {
                        write.write_all(b"221 bye\r\n").await.unwrap();
                        break;
                    }
                    _ => b"502 not here\r\n",
                };
                write.write_all(reply).await.unwrap();
            }
        });
        (port, lines, task)
    }

    #[tokio::test]
    async fn messages_go_through_the_smtp_server() {
        let (port, lines, sink) = smtp_sink().await;
        let config = SmtpConfig {
            enabled: true,
            host: Some("127.0.0.1".to_owned()),
            port,
            security: SmtpSecurity::None,
            username: None,
            password_file: None,
            from: Some("Gono Cloud <cloud@example.com>".to_owned()),
        };
        let base_url = Url::parse("https://cloud.example.com").unwrap();
        let mailer = SmtpMailer::new(&config, &base_url).unwrap();
        assert_eq!(mailer.server(), format!("127.0.0.1:{port} (none)"));
        assert!(!format!("{mailer:?}").contains("Credentials"));
        let message = reset_code(Lang::En, &base_url, "alice", "123456");
        mailer
            .send("alice@example.org", &message.subject, &message.text)
            .await
            .unwrap();
        sink.await.unwrap();

        let lines = lines.lock().unwrap().clone();
        let text = lines.join("\n");
        assert!(
            lines
                .first()
                .is_some_and(|line| line == "EHLO cloud.example.com"),
            "{text}"
        );
        assert!(
            lines.contains(&"MAIL FROM:<cloud@example.com>".to_owned()),
            "{text}"
        );
        assert!(
            lines.contains(&"RCPT TO:<alice@example.org>".to_owned()),
            "{text}"
        );
        assert!(
            text.contains("From: \"Gono Cloud\" <cloud@example.com>")
                || text.contains("From: Gono Cloud <cloud@example.com>"),
            "{text}"
        );
        assert!(text.contains("To: alice@example.org"), "{text}");
        assert!(
            text.contains(&format!("Subject: {}", message.subject)),
            "{text}"
        );
        assert!(
            text.contains("Content-Type: text/plain; charset=utf-8"),
            "{text}"
        );
        assert!(
            text.contains("Message-ID: <") && text.contains("@example.com>"),
            "{text}"
        );
        assert!(text.contains("123456"), "{text}");
        assert!(
            text.contains("https://cloud.example.com/login/reset"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_server_that_does_not_answer_is_an_error() {
        // A port nobody listens on: the connection is refused at once.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let config = SmtpConfig {
            enabled: true,
            host: Some("127.0.0.1".to_owned()),
            port,
            security: SmtpSecurity::None,
            username: None,
            password_file: None,
            from: Some("cloud@example.com".to_owned()),
        };
        let mailer =
            SmtpMailer::new(&config, &Url::parse("http://localhost:8080").unwrap()).unwrap();
        let err = mailer
            .send("alice@example.org", "s", "secret 123456")
            .await
            .unwrap_err();
        assert!(!err.0.contains("123456"), "{err}");
    }

    #[test]
    fn a_missing_password_file_stops_the_start() {
        let config = SmtpConfig {
            enabled: true,
            host: Some("smtp.example.com".to_owned()),
            port: 465,
            security: SmtpSecurity::Tls,
            username: Some("cloud".to_owned()),
            password_file: Some("/nonexistent/gono-cloud/smtp-password".into()),
            from: Some("cloud@example.com".to_owned()),
        };
        let err = SmtpMailer::new(&config, &Url::parse("https://cloud.example.com").unwrap())
            .unwrap_err();
        assert!(format!("{err:#}").contains("smtp.password_file"), "{err:#}");
    }

    #[test]
    fn messages_name_the_server_and_carry_only_their_code() {
        let base_url = Url::parse("https://cloud.example.com/").unwrap();
        for lang in [Lang::En, Lang::Zh] {
            let bind = bind_code(lang, &base_url, "024680");
            assert!(
                bind.text.contains("024680") && bind.text.contains("https://cloud.example.com")
            );
            assert!(!format!("{bind:?}").contains("024680"));
            let reset = reset_code(lang, &base_url, "alice", "135791");
            assert!(reset.text.contains("alice") && reset.text.contains("135791"));
            assert!(
                reset.text.contains("https://cloud.example.com/login/reset"),
                "{}",
                reset.text
            );
            for notice in [
                password_reset(lang, &base_url, "alice"),
                address_replaced(lang, &base_url, "alice"),
                address_removed(lang, &base_url, "alice"),
            ] {
                assert!(notice.text.contains("alice") && notice.text.contains("cloud.example.com"));
                assert!(
                    !notice.text.bytes().any(|b| b.is_ascii_digit()),
                    "{}",
                    notice.text
                );
            }
        }
    }

    #[test]
    fn metered_mails_name_their_product_when_several_have_meters() {
        use gono_server_core::{credits::Notice, products::Products};

        let base_url = Url::parse("https://cloud.example.com/").unwrap();
        let drive = "[products.drive]\nname = \"Drive\"\nclass = \"licence-only\"\n\
                     services = [\"files\", \"s3\"]\n\
                     [products.drive.plans.credits-50]\ncredits = true\n\
                     [products.drive.sale.prices.CNY]\ncredits-50 = \"50\"\n\
                     [products.drive.meters.download_bytes]\nunit = \"1 GB\"\n\
                     prices.CNY = \"0.50\"\n";
        let relay = "[products.relay-pack]\nname = \"Relay pack\"\nname_zh = \"中继包\"\n\
                     class = \"licence-only\"\nservices = [\"relay\"]\n\
                     [products.relay-pack.plans.credits-10]\ncredits = true\n\
                     [products.relay-pack.sale.prices.CNY]\ncredits-10 = \"10\"\n\
                     [products.relay-pack.meters.relay_bytes]\nunit = \"1 GB\"\n\
                     prices.CNY = \"0.80\"\n";
        let two = Products::from_toml(&format!("{drive}{relay}")).unwrap();
        let low = credits_notice(
            &base_url,
            "alice",
            (&two, "relay-pack"),
            &Notice::Low,
            "¥1.00",
            "",
        );
        assert_eq!(
            low.subject,
            "Gono Cloud：你的额度快用完了（中继包） / Gono Cloud: your credits are running low \
             (Relay pack)"
        );
        for part in [
            "本邮件涉及中继包：每个按量计费的产品各有自己的额度和账单。\n\n账号 alice",
            "This is about Relay pack: each product with metered usage has credits and\nbills \
             of its own.\n\nThe account alice",
        ] {
            assert!(low.text.contains(part), "{part} in {}", low.text);
        }
        // With one product with meters, there is nothing to tell apart.
        let one = Products::from_toml(drive).unwrap();
        let low = credits_notice(
            &base_url,
            "alice",
            (&one, "drive"),
            &Notice::Low,
            "¥1.00",
            "",
        );
        assert!(!low.subject.contains("Drive"), "{}", low.subject);
        assert!(low.text.starts_with("账号 alice"), "{}", low.text);
        assert!(!low.text.contains("This is about"), "{}", low.text);
    }

    #[test]
    fn the_reminder_is_in_both_languages_at_the_sales_offset() {
        let base_url = Url::parse("https://cloud.example.com/").unwrap();
        // 2027-02-28 16:30 UTC, 2027-03-01 00:30 in Beijing.
        let ends = 1_803_832_200;
        let products = gono_server_core::products::testing();
        let app = products.find("example-app").unwrap();
        let mail = subscription_ending(
            &base_url,
            "alice",
            app,
            ends,
            8 * 3600,
            Ending::Subscription,
        );
        assert_eq!(
            mail.subject,
            "Gono Cloud：示例应用订阅即将到期 / Example App subscription ends soon"
        );
        for part in [
            "账号 alice，https://cloud.example.com",
            "你的示例应用订阅",
            // UTC+08:00 is 北京时间 to Chinese readers.
            "2027年3月1日 00:30（北京时间）到期",
            "account alice at https://cloud.example.com",
            "Mar 1, 2027, 00:30 (UTC+08:00)",
            "https://cloud.example.com/account/purchase/example-app",
        ] {
            assert!(mail.text.contains(part), "{part} in {}", mail.text);
        }
        let utc = subscription_ending(&base_url, "alice", app, ends, 0, Ending::Subscription);
        assert!(
            utc.text.contains("Feb 28, 2027, 16:30 (UTC)"),
            "{}",
            utc.text
        );
        let west = subscription_ending(
            &base_url,
            "alice",
            app,
            ends,
            -(5 * 3600 + 1800),
            Ending::Subscription,
        );
        assert!(west.text.contains("11:00 (UTC-05:30)"), "{}", west.text);
        let trial = subscription_ending(&base_url, "alice", app, ends, 8 * 3600, Ending::Trial);
        assert_eq!(
            trial.subject,
            "Gono Cloud：示例应用免费试用即将结束 / Example App free trial ends soon"
        );
        assert!(
            trial.text.contains("Your free trial of Example App"),
            "{}",
            trial.text
        );
        let updates = subscription_ending(&base_url, "alice", app, ends, 8 * 3600, Ending::Updates);
        assert_eq!(
            updates.subject,
            "Gono Cloud：示例应用升级期即将结束 / Example App updates end soon"
        );
        for part in ["永久许可", "The licence stays yours", "renew\nupdates"] {
            assert!(updates.text.contains(part), "{part} in {}", updates.text);
        }
    }
}
