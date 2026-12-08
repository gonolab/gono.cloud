//! One-time codes that sign in with an address the user receives them at, or sign up with it
//! (the `sign_in_codes` table): mailed to an email address ([`Channel::Email`]); phone numbers
//! come in a later phase. See `docs/deployment.md`, "Signing in with an email code".
//!
//! - **A code is for an address**, not an account: anyone may ask for one for any address, and
//!   whether an account has the address is looked up only when the code is entered
//!   ([`use_code`]). The account of the address signs in; if there is none, the caller may let
//!   the address sign up (`crate::users::sign_up_with_email`). Whether a code is sent at all
//!   for an address without an account is the caller's choice: the answer to the browser must
//!   not tell.
//! - **Codes** are 6 random digits ([`email::CODE_DIGITS`]), valid for [`email::CODE_TTL_SECS`]
//!   and at most [`email::MAX_ATTEMPTS`] tries, each counted before the code is compared, and a
//!   used one ends at once with every other live code of its address. A row holds an
//!   HMAC-SHA256 of the code keyed with the server's key file, as the codes of
//!   [`crate::email`] do, so a copy of the database reveals none.
//! - **Bound to the browser that asked** ([`Requester`]), as reset codes are: the row holds the
//!   keyed digest of the random value of that browser's code cookie, and a try reaches only the
//!   code of the binding it brings. A stranger who asks for codes for someone's address gets
//!   them mailed to the owner and can neither try nor end the owner's.
//! - **Limits** ([`send_code`]): one code per [`email::SEND_INTERVAL_SECS`] per address and
//!   client network ([`email::client_net`]), and within a day [`SENDS_PER_ADDRESS_AND_NET`] per
//!   address and network, [`SENDS_PER_ADDRESS`] per address from every network (the most mails
//!   an address gets), [`SENDS_PER_NET`] per network for every address (what one network can
//!   make the server send), and [`SENDS_PER_DAY`] for the whole server. The tries at the codes
//!   of one address are bounded by `SENDS_PER_ADDRESS * MAX_ATTEMPTS` a day, each only by the
//!   browser its code is bound to. Used and expired codes stay a day to be counted; [`purge`]
//!   removes them after that.
//! - **Audit.** A code that signs in to an account records `signed_in` with
//!   `method: "email_code"` and the client address, never the email address.
//!
//! Every write is one write transaction, so the limits and the attempt counts hold under
//! concurrent requests, also from other processes.

use std::net::IpAddr;

use rand::RngExt as _;
use sqlx::FromRow;

use crate::{
    audit::{self, Actor, Record},
    db::{self, Pool},
    email::{self, CODE_TTL_SECS, DAY_SECS, Key, MAX_ATTEMPTS, SEND_INTERVAL_SECS},
    error::Result,
    secret,
    users::{USER_COLUMNS, User},
};

/// Codes per address and client network within [`DAY_SECS`].
pub const SENDS_PER_ADDRESS_AND_NET: i64 = 5;

/// Codes per address within [`DAY_SECS`], from every network together.
pub const SENDS_PER_ADDRESS: i64 = 10;

/// Codes per client network within [`DAY_SECS`], for every address together.
pub const SENDS_PER_NET: i64 = 30;

/// Codes the whole server makes within [`DAY_SECS`].
pub const SENDS_PER_DAY: i64 = 2000;

/// The codes there are: 10 to the power of [`email::CODE_DIGITS`].
const CODE_SPACE: u32 = 1_000_000;

/// The label of the digests of codes ([`Key::mac`]).
const CODE_LABEL: &[u8] = b"gono-cloud sign-in code v1";

/// The label of the digests of code cookies ([`Binding`]).
const BINDING_LABEL: &[u8] = b"gono-cloud sign-in code binding v1";

/// Where a code is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Mailed to an email address, stored as `users.email` stores it
    /// ([`email::normalize_address`]).
    Email,
}

impl Channel {
    /// The stored form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Email => "email",
        }
    }

    /// The column of `users` that holds the addresses of the channel.
    const fn column(self) -> &'static str {
        match self {
            Self::Email => "email",
        }
    }

    /// The `method` of the `signed_in` records of its codes.
    pub const fn method(self) -> &'static str {
        match self {
            Self::Email => "email_code",
        }
    }
}

/// The browser a code is bound to: the keyed digest ([`Key::mac`]) of the random value of its
/// code cookie. The database holds only the digest.
#[derive(Clone, PartialEq, Eq)]
pub struct Binding([u8; 32]);

impl Binding {
    /// The binding of the code cookie value `value`.
    pub fn new(key: &Key, value: &str) -> Self {
        Self(key.mac(BINDING_LABEL, value.as_bytes()))
    }
}

impl std::fmt::Debug for Binding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Binding(..)")
    }
}

/// The browser that asks for a code: the code is bound to it and counted against its network.
#[derive(Debug, Clone)]
pub struct Requester {
    /// The binding of the browser's code cookie.
    pub binding: Binding,
    /// Its network, see [`email::client_net`].
    pub net: String,
}

impl Requester {
    /// The browser with code cookie value `cookie`, at address `ip`.
    pub fn new(key: &Key, cookie: &str, ip: IpAddr) -> Self {
        Self {
            binding: Binding::new(key, cookie),
            net: email::client_net(ip),
        }
    }
}

/// A new code: the one value to put into the message that carries it.
pub struct Code {
    /// Row id, for [`discard`].
    pub id: i64,
    /// The digits.
    pub code: String,
    /// When it ends, UNIX seconds.
    pub expires_at: i64,
}

impl std::fmt::Debug for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Code")
            .field("id", &self.id)
            .field("code", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Outcome of [`send_code`].
#[derive(Debug)]
pub enum NewCode {
    /// A new code to send.
    Code(Code),
    /// A code for this address from this network was made less than
    /// [`email::SEND_INTERVAL_SECS`] ago; this many seconds are left.
    TooSoon(i64),
    /// A daily limit is reached (see the module documentation).
    DailyLimit,
}

/// The stored digest of `code` sent by `channel` in row `id`: HMAC-SHA256 keyed with `key` over
/// a label, the id (8 bytes, big endian), the channel and a NUL, and the code.
fn code_digest(key: &Key, id: i64, channel: Channel, code: &str) -> [u8; 32] {
    let mut message = id.to_be_bytes().to_vec();
    message.extend_from_slice(channel.as_str().as_bytes());
    message.push(0);
    message.extend_from_slice(code.as_bytes());
    key.mac(CODE_LABEL, &message)
}

/// The codes made after `since` that match the optional filters, inside `tx`: how many, and
/// when the last was made (0 for none).
async fn made_since(
    tx: &mut db::Tx,
    channel_address: Option<(Channel, &str)>,
    net: Option<&str>,
    since: i64,
) -> Result<(i64, i64)> {
    let (channel, address) = channel_address.unzip();
    Ok(sqlx::query_as(
        "SELECT COUNT(*), COALESCE(MAX(created_at), 0) FROM sign_in_codes \
         WHERE created_at > ? AND (? IS NULL OR (channel = ? AND address = ?)) \
         AND (? IS NULL OR client_net = ?)",
    )
    .bind(since)
    .bind(channel.map(Channel::as_str))
    .bind(channel.map(Channel::as_str))
    .bind(address)
    .bind(net)
    .bind(net)
    .fetch_one(&mut **tx)
    .await?)
}

/// Makes a new code to send by `channel` to `address` (stored form), bound to `requester`,
/// within the limits of the module documentation, and ends the earlier live codes of the same
/// address and browser. The caller sends the code, and calls [`discard`] if that fails.
pub async fn send_code(
    pool: &Pool,
    key: &Key,
    channel: Channel,
    address: &str,
    requester: &Requester,
    now: i64,
) -> Result<NewCode> {
    let since = now - DAY_SECS;
    let net = requester.net.as_str();
    let mut tx = db::begin_immediate(pool).await?;
    let (here, last) = made_since(&mut tx, Some((channel, address)), Some(net), since).await?;
    if here > 0 && last > now - SEND_INTERVAL_SECS {
        // A clock that went back must not make the wait longer than the interval.
        return Ok(NewCode::TooSoon(
            (last + SEND_INTERVAL_SECS - now).clamp(1, SEND_INTERVAL_SECS),
        ));
    }
    let over = here >= SENDS_PER_ADDRESS_AND_NET
        || made_since(&mut tx, Some((channel, address)), None, since)
            .await?
            .0
            >= SENDS_PER_ADDRESS
        || made_since(&mut tx, None, Some(net), since).await?.0 >= SENDS_PER_NET
        || made_since(&mut tx, None, None, since).await?.0 >= SENDS_PER_DAY;
    if over {
        return Ok(NewCode::DailyLimit);
    }
    sqlx::query(
        "UPDATE sign_in_codes SET expires_at = ? \
         WHERE channel = ? AND address = ? AND client_binding = ? AND expires_at > ?",
    )
    .bind(now)
    .bind(channel.as_str())
    .bind(address)
    .bind(&requester.binding.0[..])
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let id = db::next_id(&mut tx, "sign_in_codes").await?;
    let code = format!("{:06}", rand::rng().random_range(0..CODE_SPACE));
    let expires_at = now + CODE_TTL_SECS;
    sqlx::query(
        "INSERT INTO sign_in_codes (id, channel, address, code_hash, client_binding, client_net, \
         created_at, expires_at, attempts) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0)",
    )
    .bind(id)
    .bind(channel.as_str())
    .bind(address)
    .bind(&code_digest(key, id, channel, &code)[..])
    .bind(&requester.binding.0[..])
    .bind(net)
    .bind(now)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(NewCode::Code(Code {
        id,
        code,
        expires_at,
    }))
}

/// Ends the code of row `id`, which could not be sent. It still counts towards the limits: a
/// failing mail server must not turn them off.
pub async fn discard(pool: &Pool, id: i64, now: i64) -> Result<()> {
    let mut tx = db::begin_immediate(pool).await?;
    sqlx::query("UPDATE sign_in_codes SET expires_at = ? WHERE id = ? AND expires_at > ?")
        .bind(now)
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// The account that has `address` (stored form) for `channel`, if any.
pub async fn account(pool: &Pool, channel: Channel, address: &str) -> Result<Option<User>> {
    let sql = format!(
        "SELECT {USER_COLUMNS} FROM users u WHERE {} = ?",
        channel.column()
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(address)
        .fetch_optional(pool)
        .await?)
}

#[derive(FromRow)]
struct CodeRow {
    id: i64,
    code_hash: Vec<u8>,
    attempts: i64,
}

/// Outcome of [`use_code`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Used {
    /// The code is right, and this account has the address. If it is enabled or waits for its
    /// deletion, `signed_in` is recorded; a disabled one is the caller's to refuse.
    Account(Box<User>),
    /// The code is right, and no account has the address: it may sign up.
    NoAccount,
    /// The code is wrong; it takes this many more tries (0: it has ended).
    Wrong(i64),
    /// No code waits for this address and browser: none was asked for, it expired, was
    /// replaced, was used or took too many tries.
    Expired,
}

/// Takes one try at the live code sent by `channel` to `address` (stored form) for the browser
/// of `binding`: the try is counted before the code is compared, and a code of another binding
/// is not found, so it counts no try. A right code ends every live code of the address and
/// names the account that has it (see [`Used`]).
#[allow(clippy::too_many_arguments)]
pub async fn use_code(
    pool: &Pool,
    key: &Key,
    channel: Channel,
    address: &str,
    binding: &Binding,
    code: &str,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Used> {
    let mut tx = db::begin_immediate(pool).await?;
    let row: Option<CodeRow> = sqlx::query_as(
        "SELECT id, code_hash, attempts FROM sign_in_codes \
         WHERE channel = ? AND address = ? AND client_binding = ? AND expires_at > ? \
         AND attempts < ? ORDER BY id DESC LIMIT 1",
    )
    .bind(channel.as_str())
    .bind(address)
    .bind(&binding.0[..])
    .bind(now)
    .bind(MAX_ATTEMPTS)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(Used::Expired);
    };
    sqlx::query("UPDATE sign_in_codes SET attempts = attempts + 1 WHERE id = ?")
        .bind(row.id)
        .execute(&mut *tx)
        .await?;
    if !secret::constant_time_eq(&code_digest(key, row.id, channel, code), &row.code_hash) {
        tx.commit().await?;
        return Ok(Used::Wrong(MAX_ATTEMPTS - row.attempts - 1));
    }
    sqlx::query(
        "UPDATE sign_in_codes SET expires_at = ? \
         WHERE channel = ? AND address = ? AND expires_at > ?",
    )
    .bind(now)
    .bind(channel.as_str())
    .bind(address)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let sql = format!(
        "SELECT {USER_COLUMNS} FROM users u WHERE {} = ?",
        channel.column()
    );
    let user: Option<User> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(address)
        .fetch_optional(&mut *tx)
        .await?;
    let used = match user {
        Some(user) => {
            if user.enabled || user.deleting_at.is_some() {
                audit::record_in(
                    &mut tx,
                    &Record::new(user.id, "signed_in", Actor::User)
                        .client_ip(client_ip)
                        .details(serde_json::json!({ "method": channel.method() })),
                    now,
                )
                .await?;
            }
            Used::Account(Box::new(user))
        }
        None => Used::NoAccount,
    };
    tx.commit().await?;
    Ok(used)
}

/// Deletes the rows of codes made at least [`DAY_SECS`] before `now` that have ended (expired,
/// used, or out of tries): the daily limits no longer count them. Returns how many went.
pub async fn purge(pool: &Pool, now: i64) -> Result<u64> {
    let mut tx = db::begin_immediate(pool).await?;
    let purged = sqlx::query(
        "DELETE FROM sign_in_codes WHERE created_at <= ? AND (expires_at <= ? OR attempts >= ?)",
    )
    .bind(now - DAY_SECS)
    .bind(now)
    .bind(MAX_ATTEMPTS)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(purged)
}
