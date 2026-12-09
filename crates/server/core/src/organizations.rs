//! Organizations and their seats (design D16, section 6.3, template T6).
//!
//! - **An organization** has a name, one payer (an account) and members: accounts that
//!   accepted an invitation, the payer included. An account belongs to one organization at
//!   most. No files are shared and there are no roles beyond the payer (D16): members keep their
//!   own files, devices, quotas and entitlements.
//! - **Its holder.** What an organization buys belongs to an account of its own, its holder:
//!   created with the organization, disabled, without a password or an identity, so that nobody
//!   signs in as it, and left out of the lists of accounts. The commerce engine keeps the
//!   organization's entitlements, orders, refunds, billing account and bills under the holder's
//!   id like any account's ([`crate::entitlements`], [`crate::orders`], [`crate::credits`],
//!   [`crate::bills`]); its payer acts for it ([`acts_for`]), and mails about it go to the payer
//!   ([`crate::users::addressee`]). Only products with `organizations = true` are sold to it.
//! - **Invitations** ([`invite`], [`accept`]): the payer makes one per person, a code of
//!   [`CODE_LEN`] characters and a link that carries it, valid for [`INVITE_SECS`] and once.
//! - **Seats.** The seats of an organization's entitlement (its tier's, with add-on seats bought
//!   for the rest of a period, [`crate::quotes`]) count members. The payer assigns them
//!   ([`assign`]): a member with a seat of a product gets the organization's licence tokens
//!   ([`crate::entitlements::issue`], at most the product's `member_devices` devices) and the
//!   services its tier grants ([`crate::services`] reads the holder's `service_grants` through
//!   the seat), and its tier's quota, as if it held the entitlement itself. A member that leaves
//!   or loses its seat keeps the tokens its devices hold until they expire; services, which the
//!   server checks live, close at once. When an organization has fewer seats than it assigned
//!   (its add-on seats ended, it moved to a tier with fewer), the latest assignments go back to
//!   the pool ([`trim`]). A seat of an entitlement that lapsed stays assigned and gives nothing
//!   until the entitlement is renewed.
//! - **The history of seats** (D41, [`SeatPeriod`]): who used which organization's entitlement
//!   through a seat, from when to when, and why it ended ([`SeatEnd`]): taken back, the member
//!   left or was removed, the organization has fewer seats, its entitlement ended ([`follow`])
//!   or it was dissolved. The quota review ([`crate::quota`]) reads it: file services a seat
//!   gave and no longer gives start the grace period of D18, as when a tier of the account's
//!   own lapses, and a seat given again ends it. The member is told by mail when a seat ends for
//!   any reason but its leaving ([`seat_notices`]).
//! - **Events** (D47, [`crate::events`]): `seat.assigned` and `seat.removed` go to the plugin of
//!   the seat's product, as the history starts and ends a period; `member.joined` and
//!   `member.left` to the plugins of the products the organization holds (an entitlement of its
//!   holder, lapsed or not). An account deleted sends `account.deleted` instead.
//! - **Its own and a seat.** A member that holds an entitlement of the same product itself uses
//!   whichever is better at the moment, as the time line orders tiers: the higher tier, at equal
//!   tiers the one that runs longer. Its tokens name the member's own account either way.
//! - **Bills.** An admin may make an organization postpaid ([`crate::credits::set_postpaid`] on
//!   the holder): its members' metered usage then goes on the organization's monthly bills,
//!   which the payer pays, and an overdue organization bill takes its members' metered services
//!   to their free tier ([`crate::services`]).
//! - **Ending.** A member may leave, the payer may remove a member, an admin may change the
//!   payer, and the payer may hand the organization to another member. An account that pays for
//!   an organization cannot be deleted (D19, [`crate::deletion::Blocker::PaysForOrganization`])
//!   until it hands it over or dissolves it ([`dissolve`]); dissolving deletes the holder like an
//!   account, whose orders and bills stay anonymized for the books (D25).
//! - Every change is audited on the accounts it touches (`organization.*`).

use std::net::IpAddr;

use rand::RngExt as _;
use serde_json::json;
use sqlx::{AnyConnection, FromRow};

use crate::{
    audit::{self, Actor, Record},
    credits::By,
    db::{self, Pool, Text, Tx},
    entitlements::{self, Entitlement},
    error::{Error, Result},
    events::{self, Event},
    products::{Product, Products},
};

/// How long an invitation is valid, in seconds (7 days).
pub const INVITE_SECS: i64 = 7 * 24 * 60 * 60;

/// Characters of an invitation's code.
pub const CODE_LEN: usize = 12;

/// The most characters of an organization's name.
pub const MAX_NAME_CHARS: usize = 64;

/// The most invitations of an organization that wait at once.
pub const MAX_PENDING: i64 = 100;

/// Crockford's base32, as activation codes use it.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// An organization.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct Organization {
    /// Row id.
    pub id: i64,
    /// Its name for people.
    #[sqlx(try_from = "Text")]
    pub name: String,
    /// The account that holds what it buys.
    pub holder_id: i64,
    /// The account that pays for it.
    pub payer_id: i64,
    /// When it was made.
    pub created_at: i64,
    /// When it last changed.
    pub updated_at: i64,
}

const COLUMNS: &str = "o.id, o.name, o.holder_id, o.payer_id, o.created_at, o.updated_at";

/// An account's place in its organization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Membership {
    /// The organization.
    pub organization: Organization,
    /// The account pays for it.
    pub payer: bool,
    /// When it joined.
    pub joined_at: i64,
}

/// A member of an organization.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct Member {
    /// The account.
    pub user_id: i64,
    /// Its username.
    #[sqlx(try_from = "Text")]
    pub username: String,
    /// Its display name.
    #[sqlx(try_from = "Text")]
    pub display_name: String,
    /// When it joined.
    pub joined_at: i64,
}

/// An invitation.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct Invitation {
    /// Row id.
    pub id: i64,
    /// The organization.
    pub org_id: i64,
    /// Its code, [`CODE_LEN`] characters ([`format_code`] groups them).
    #[sqlx(try_from = "Text")]
    pub code: String,
    /// When it was made.
    pub created_at: i64,
    /// When it stops being valid.
    pub expires_at: i64,
    /// The account that accepted it, while that account exists.
    pub used_by: Option<i64>,
    /// When it was accepted.
    pub used_at: Option<i64>,
}

impl Invitation {
    /// Whether it may still be accepted at `now`.
    pub fn is_open(&self, now: i64) -> bool {
        self.used_at.is_none() && now < self.expires_at
    }
}

/// A seat the payer assigned.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct Assignment {
    /// The product.
    #[sqlx(try_from = "Text")]
    pub product: String,
    /// The member.
    pub user_id: i64,
    /// Its username.
    #[sqlx(try_from = "Text")]
    pub username: String,
    /// When the seat was assigned.
    pub assigned_at: i64,
}

/// An organization's entitlement to a product and its seats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holding {
    /// The entitlement, held by the organization's holder, lapsed or not.
    pub entitlement: Entitlement,
    /// Seats assigned to members.
    pub assigned: i64,
}

/// A seat a member holds.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct Seat {
    /// The organization.
    pub org_id: i64,
    /// Its name.
    #[sqlx(try_from = "Text")]
    pub org_name: String,
    /// Its holder, whose entitlement the seat uses.
    pub holder_id: i64,
    /// The product.
    #[sqlx(try_from = "Text")]
    pub product: String,
    /// When it was assigned.
    pub assigned_at: i64,
}

/// Why a seat ended ([`SeatPeriod`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatEnd {
    /// The payer or an admin took it back.
    TakenBack,
    /// The member left the organization.
    Left,
    /// The payer or an admin removed the member from the organization.
    Removed,
    /// The organization has fewer seats than it assigned: its add-on seats ended, or it moved
    /// to a tier with fewer ([`trim`]).
    Reduced,
    /// The organization's entitlement ended; the seat stays assigned, and is given again when
    /// the entitlement is renewed ([`follow`]).
    Lapsed,
    /// The organization was dissolved.
    Dissolved,
}

impl SeatEnd {
    /// Every reason.
    pub const ALL: [Self; 6] = [
        Self::TakenBack,
        Self::Left,
        Self::Removed,
        Self::Reduced,
        Self::Lapsed,
        Self::Dissolved,
    ];

    /// The stored form, as events and APIs name it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TakenBack => "taken_back",
            Self::Left => "left",
            Self::Removed => "removed",
            Self::Reduced => "reduced",
            Self::Lapsed => "lapsed",
            Self::Dissolved => "dissolved",
        }
    }

    /// The reason stored as `text`.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|end| end.as_str() == text)
    }

    /// Whether the member is told by mail: always, unless it left of its own accord.
    pub const fn is_told(self) -> bool {
        !matches!(self, Self::Left)
    }
}

/// A stretch of time in which a member used an organization's entitlement through a seat: the
/// history of seats (D41). It starts when the seat is assigned while the entitlement is active,
/// or when the entitlement is active again for a seat still assigned; it ends for a
/// [`SeatEnd`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatPeriod {
    /// Row id.
    pub id: i64,
    /// The organization, which may have been dissolved since.
    pub org_id: i64,
    /// Its name: the latest while the period runs, else the one it had when the period ended.
    pub org_name: String,
    /// The product.
    pub product: String,
    /// The tier the seat gives, or gave last.
    pub tier: String,
    /// The member.
    pub user_id: i64,
    /// Its username.
    pub username: String,
    /// When it started.
    pub started_at: i64,
    /// When it ended and why; `None` while it runs.
    pub ended: Option<(i64, SeatEnd)>,
}

#[derive(FromRow)]
struct SeatPeriodRow {
    id: i64,
    org_id: i64,
    org_name: Text,
    product: Text,
    tier: Text,
    user_id: i64,
    username: Text,
    started_at: i64,
    ended_at: Option<i64>,
    reason: Option<Text>,
}

impl From<SeatPeriodRow> for SeatPeriod {
    fn from(row: SeatPeriodRow) -> Self {
        Self {
            id: row.id,
            org_id: row.org_id,
            org_name: row.org_name.0,
            product: row.product.0,
            tier: row.tier.0,
            user_id: row.user_id,
            username: row.username.0,
            started_at: row.started_at,
            ended: row
                .ended_at
                .zip(row.reason.and_then(|reason| SeatEnd::parse(&reason.0))),
        }
    }
}

const PERIOD_COLUMNS: &str = "h.id, h.org_id, h.org_name, h.product, h.tier, h.user_id, \
     u.username, h.started_at, h.ended_at, h.reason";

/// A seat that ended and whose member is still to be told by mail ([`seat_notices`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatNotice {
    /// The period of the seat that ended.
    pub period: SeatPeriod,
    /// Why it ended.
    pub end: SeatEnd,
    /// When.
    pub ended_at: i64,
}

/// How long after a seat ended its member may still be told: a mail found later is dropped.
pub const SEAT_NOTICE_SECS: i64 = 7 * 24 * 60 * 60;

/// Why an organization did not change as asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The account belongs to an organization already.
    InOrganization,
    /// The account is not a member of the organization.
    NotMember,
    /// The payer cannot leave or be removed: it hands the organization over or dissolves it.
    Payer,
    /// No invitation has the code.
    UnknownCode,
    /// The invitation expired.
    Expired,
    /// The invitation was accepted already.
    Used,
    /// Too many invitations wait.
    TooManyInvitations,
    /// The product is not sold to organizations (`organizations = true`).
    NotForOrganizations,
    /// The organization holds no entitlement of the product that runs now.
    NotHeld,
    /// Every seat is assigned.
    NoSeat,
    /// The member has a seat of the product already.
    Assigned,
    /// A bill of the organization is to be paid: pay it first.
    UnpaidBill,
    /// The account is an organization's holder, which cannot join or pay.
    Holder,
    /// The name is empty, too long or has control characters.
    Name,
}

impl Refusal {
    /// The code APIs answer with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InOrganization => "in_organization",
            Self::NotMember => "not_member",
            Self::Payer => "payer",
            Self::UnknownCode => "unknown_code",
            Self::Expired => "expired",
            Self::Used => "used",
            Self::TooManyInvitations => "too_many_invitations",
            Self::NotForOrganizations => "not_for_organizations",
            Self::NotHeld => "not_held",
            Self::NoSeat => "no_seat",
            Self::Assigned => "assigned",
            Self::UnpaidBill => "unpaid_bill",
            Self::Holder => "holder",
            Self::Name => "name",
        }
    }
}

/// `name` trimmed, if it is a valid name: 1 to [`MAX_NAME_CHARS`] characters, no control
/// characters.
pub fn valid_name(name: &str) -> Option<String> {
    let name = name.trim();
    (!name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && !name.chars().any(char::is_control))
    .then(|| name.to_owned())
}

/// A new random invitation code.
fn new_code() -> String {
    let mut rng = rand::rng();
    (0..CODE_LEN)
        .map(|_| char::from(ALPHABET[rng.random_range(0..ALPHABET.len())]))
        .collect()
}

/// The code `input` names, as a person types or pastes it, or the code in a link: hyphens,
/// white space and the case are ignored, and `I`, `L` and `O` read as `1`, `1` and `0`. `None`
/// unless exactly [`CODE_LEN`] characters of the alphabet remain.
pub fn parse_code(input: &str) -> Option<String> {
    let mut code = String::with_capacity(CODE_LEN);
    for c in input.chars() {
        if c.is_whitespace() || c == '-' {
            continue;
        }
        let c = match c.to_ascii_uppercase() {
            'I' | 'L' => '1',
            'O' => '0',
            c => c,
        };
        if !c.is_ascii() || !ALPHABET.contains(&(c as u8)) || code.len() == CODE_LEN {
            return None;
        }
        code.push(c);
    }
    (code.len() == CODE_LEN).then_some(code)
}

/// A code for people, in groups of four: `ABCD-EFGH-JKMN`.
pub fn format_code(code: &str) -> String {
    code.as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

/// The organization `id`.
pub async fn get(pool: &Pool, id: i64) -> Result<Option<Organization>> {
    let mut conn = pool.acquire().await?;
    get_in(&mut conn, id).await
}

async fn get_in(conn: &mut AnyConnection, id: i64) -> Result<Option<Organization>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM organizations o WHERE o.id = ?"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// The organization whose holder is `holder_id`, if that account is one's.
pub async fn of_holder(pool: &Pool, holder_id: i64) -> Result<Option<Organization>> {
    let mut conn = pool.acquire().await?;
    of_holder_in(&mut conn, holder_id).await
}

/// [`of_holder`] inside a transaction or on a connection.
pub async fn of_holder_in(
    conn: &mut AnyConnection,
    holder_id: i64,
) -> Result<Option<Organization>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM organizations o WHERE o.holder_id = ?"
    )))
    .bind(holder_id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// The organization account `payer_id` pays for, if any.
pub async fn paid_by(pool: &Pool, payer_id: i64) -> Result<Option<Organization>> {
    let mut conn = pool.acquire().await?;
    paid_by_in(&mut conn, payer_id).await
}

/// [`paid_by`] inside a transaction or on a connection.
pub async fn paid_by_in(conn: &mut AnyConnection, payer_id: i64) -> Result<Option<Organization>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM organizations o WHERE o.payer_id = ?"
    )))
    .bind(payer_id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// The organization account `user_id` belongs to, and its place there.
pub async fn of_user(pool: &Pool, user_id: i64) -> Result<Option<Membership>> {
    let mut conn = pool.acquire().await?;
    of_user_in(&mut conn, user_id).await
}

async fn of_user_in(conn: &mut AnyConnection, user_id: i64) -> Result<Option<Membership>> {
    #[derive(FromRow)]
    struct Row {
        #[sqlx(flatten)]
        organization: Organization,
        joined_at: i64,
    }
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS}, m.joined_at FROM organization_members m \
         JOIN organizations o ON o.id = m.org_id WHERE m.user_id = ?"
    )))
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|row| Membership {
        payer: row.organization.payer_id == user_id,
        organization: row.organization,
        joined_at: row.joined_at,
    }))
}

/// Whether account `user_id` is an organization's holder.
pub async fn is_holder_in(conn: &mut AnyConnection, user_id: i64) -> Result<bool> {
    Ok(of_holder_in(conn, user_id).await?.is_some())
}

/// Whether account `user_id` may act for account `account_id`: it is that account, or it pays
/// for the organization `account_id` holds for. The account pages let a payer see and pay its
/// organization's orders and bills this way.
pub async fn acts_for(pool: &Pool, user_id: i64, account_id: i64) -> Result<bool> {
    if user_id == account_id {
        return Ok(true);
    }
    let found: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM organizations WHERE holder_id = ? AND payer_id = ?")
            .bind(account_id)
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(found.is_some())
}

/// Every organization with its number of members, by name.
pub async fn list(pool: &Pool) -> Result<Vec<(Organization, i64)>> {
    #[derive(FromRow)]
    struct Row {
        #[sqlx(flatten)]
        organization: Organization,
        members: i64,
    }
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS}, (SELECT COUNT(*) FROM organization_members m WHERE m.org_id = o.id) \
         AS members FROM organizations o ORDER BY o.name, o.id"
    )))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.organization, row.members))
        .collect())
}

/// The members of organization `org_id`, the earliest first.
pub async fn members(pool: &Pool, org_id: i64) -> Result<Vec<Member>> {
    Ok(sqlx::query_as(
        "SELECT m.user_id, u.username, u.display_name, m.joined_at FROM organization_members m \
         JOIN users u ON u.id = m.user_id WHERE m.org_id = ? ORDER BY m.joined_at, m.user_id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?)
}

/// The invitations of organization `org_id` that were not accepted, latest first.
pub async fn invitations(pool: &Pool, org_id: i64) -> Result<Vec<Invitation>> {
    Ok(sqlx::query_as(
        "SELECT id, org_id, code, created_at, expires_at, used_by, used_at \
         FROM organization_invitations WHERE org_id = ? AND used_at IS NULL ORDER BY id DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?)
}

/// The invitation of `code` (as [`parse_code`] reads it) and its organization.
pub async fn invitation(pool: &Pool, code: &str) -> Result<Option<(Invitation, Organization)>> {
    let Some(code) = parse_code(code) else {
        return Ok(None);
    };
    let invitation: Option<Invitation> = sqlx::query_as(
        "SELECT id, org_id, code, created_at, expires_at, used_by, used_at \
         FROM organization_invitations WHERE code = ?",
    )
    .bind(&code)
    .fetch_optional(pool)
    .await?;
    let Some(invitation) = invitation else {
        return Ok(None);
    };
    Ok(get(pool, invitation.org_id)
        .await?
        .map(|organization| (invitation, organization)))
}

/// The seats assigned in organization `org_id`, by product and then the earliest first.
pub async fn assignments(pool: &Pool, org_id: i64) -> Result<Vec<Assignment>> {
    Ok(sqlx::query_as(
        "SELECT s.product, s.user_id, u.username, s.assigned_at FROM organization_seats s \
         JOIN users u ON u.id = s.user_id WHERE s.org_id = ? \
         ORDER BY s.product, s.assigned_at, s.user_id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?)
}

/// The entitlements of `organization` at `now`, lapsed or not, with the seats it assigned.
pub async fn holdings(
    pool: &Pool,
    products: &Products,
    organization: &Organization,
    now: i64,
) -> Result<Vec<Holding>> {
    let assigned: Vec<(Text, i64)> = sqlx::query_as(
        "SELECT product, COUNT(*) FROM organization_seats WHERE org_id = ? GROUP BY product",
    )
    .bind(organization.id)
    .fetch_all(pool)
    .await?;
    Ok(
        entitlements::list(pool, products, organization.holder_id, now)
            .await?
            .into_iter()
            .map(|entitlement| Holding {
                assigned: assigned
                    .iter()
                    .find(|(product, _)| product.0 == entitlement.product)
                    .map_or(0, |(_, count)| *count),
                entitlement,
            })
            .collect(),
    )
}

/// The seat of `product` account `user_id` holds, if any.
pub(crate) async fn seat_in(
    conn: &mut AnyConnection,
    user_id: i64,
    product: &str,
) -> Result<Option<Seat>> {
    Ok(sqlx::query_as(
        "SELECT o.id AS org_id, o.name AS org_name, o.holder_id, s.product, s.assigned_at \
         FROM organization_seats s JOIN organizations o ON o.id = s.org_id \
         WHERE s.user_id = ? AND s.product = ?",
    )
    .bind(user_id)
    .bind(product)
    .fetch_optional(&mut *conn)
    .await?)
}

/// The seats account `user_id` holds, by product.
pub async fn seats_of(pool: &Pool, user_id: i64) -> Result<Vec<Seat>> {
    Ok(sqlx::query_as(
        "SELECT o.id AS org_id, o.name AS org_name, o.holder_id, s.product, s.assigned_at \
         FROM organization_seats s JOIN organizations o ON o.id = s.org_id \
         WHERE s.user_id = ? ORDER BY s.product",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?)
}

/// The account whose credits or bills of `product` pay for the metered usage of `product` by
/// account `user_id`: the holder of its organization while that organization pays the product
/// afterwards, else the account itself ([`crate::services`]'s `billed_to!`).
pub async fn billed_to_in(conn: &mut AnyConnection, user_id: i64, product: &str) -> Result<i64> {
    // The product is the first parameter: `billed_to!` names it before `u.id = ?`.
    let sql = concat!(
        "SELECT ",
        crate::services::billed_to!("?"),
        " FROM users u WHERE u.id = ?"
    );
    Ok(sqlx::query_scalar::<_, i64>(sql)
        .bind(product)
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?
        .unwrap_or(user_id))
}

/// Records inside `tx` that the metered usage of `members` of `organization` is no longer paid
/// by it from `now` (`postpaid_membership_ends`): of `product`, or of every product it pays
/// afterwards. File services its metering opened for them and nothing opens now start the grace
/// period of D18 ([`crate::quota`]).
pub(crate) async fn postpaid_ended_in(
    tx: &mut Tx,
    organization: &Organization,
    members: &[i64],
    product: Option<&str>,
    now: i64,
) -> Result<()> {
    let products: Vec<Text> = match product {
        Some(product) => vec![Text(product.to_owned())],
        None => {
            sqlx::query_scalar(
                "SELECT product FROM billing_accounts WHERE user_id = ? AND postpaid = 1 \
                 ORDER BY product",
            )
            .bind(organization.holder_id)
            .fetch_all(&mut **tx)
            .await?
        }
    };
    for product in &products {
        for member in members {
            sqlx::query("DELETE FROM postpaid_membership_ends WHERE user_id = ? AND product = ?")
                .bind(member)
                .bind(&product.0)
                .execute(&mut **tx)
                .await?;
            sqlx::query(
                "INSERT INTO postpaid_membership_ends (user_id, product, org_id, ended_at) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(member)
            .bind(&product.0)
            .bind(organization.id)
            .bind(now)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(())
}

/// Writes `kind` on account `user_id`, about `organization`, by `by`.
async fn audit_in(
    tx: &mut Tx,
    user_id: i64,
    kind: &'static str,
    organization: &Organization,
    by: &By<'_>,
    mut details: serde_json::Value,
    now: i64,
) -> Result<()> {
    details["organization"] = json!(organization.id);
    details["name"] = json!(organization.name);
    if let Some(admin) = by.admin {
        details["admin"] = json!(admin);
    }
    audit::record_in(
        tx,
        &Record::new(user_id, kind, by.actor)
            .client_ip(by.client_ip)
            .details(details),
        now,
    )
    .await
}

/// Queues `event` of member `user_id` inside `tx` for the plugins of the products
/// `organization` holds (an entitlement of its holder, lapsed or not) that take events: the
/// membership events `member.joined` and `member.left`.
async fn queue_membership_in(
    tx: &mut Tx,
    organization: &Organization,
    user_id: i64,
    event: &Event,
    now: i64,
) -> Result<()> {
    let products: Vec<Text> = sqlx::query_scalar(
        "SELECT product FROM entitlements WHERE user_id = ? AND paid_until > 0 ORDER BY product",
    )
    .bind(organization.holder_id)
    .fetch_all(&mut **tx)
    .await?;
    for product in products {
        events::queue_in(tx, user_id, &product.0, event, now).await?;
    }
    Ok(())
}

/// Starts the period of member `user_id`'s seat of `product` of `organization` at `now`, of
/// `tier`, inside `tx`, and queues `seat.assigned` for `reason` (`assigned` or `renewed`).
async fn open_seat_in(
    tx: &mut Tx,
    organization: &Organization,
    product: &str,
    tier: &str,
    user_id: i64,
    reason: &str,
    now: i64,
) -> Result<()> {
    let id = db::next_id(tx, "organization_seat_history").await?;
    sqlx::query(
        "INSERT INTO organization_seat_history \
         (id, org_id, org_name, product, tier, user_id, started_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(organization.id)
    .bind(&organization.name)
    .bind(product)
    .bind(tier)
    .bind(user_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    let event = Event::SeatAssigned {
        organization: organization.id,
        name: organization.name.clone(),
        product: product.to_owned(),
        tier: tier.to_owned(),
        reason: reason.to_owned(),
    };
    events::queue_in(tx, user_id, product, &event, now).await?;
    Ok(())
}

/// Ends the running period of member `user_id`'s seat of `product` of `organization` for
/// `end`, at `at` (never before it started), inside `tx`, and queues `seat.removed`. Nothing
/// when no period runs: the seat of an entitlement that lapsed ended already.
async fn end_seat_in(
    tx: &mut Tx,
    organization: &Organization,
    product: &str,
    user_id: i64,
    end: SeatEnd,
    at: i64,
    now: i64,
) -> Result<()> {
    let open: Option<(i64, Text, i64)> = sqlx::query_as(
        "SELECT id, tier, started_at FROM organization_seat_history \
         WHERE org_id = ? AND product = ? AND user_id = ? AND ended_at IS NULL",
    )
    .bind(organization.id)
    .bind(product)
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((id, tier, started_at)) = open else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE organization_seat_history SET ended_at = ?, reason = ?, notice_due = ?, \
         org_name = ? WHERE id = ?",
    )
    .bind(at.max(started_at))
    .bind(end.as_str())
    .bind(i64::from(end.is_told()))
    .bind(&organization.name)
    .bind(id)
    .execute(&mut **tx)
    .await?;
    let event = Event::SeatRemoved {
        organization: organization.id,
        name: organization.name.clone(),
        product: product.to_owned(),
        tier: tier.0,
        reason: end.as_str().to_owned(),
    };
    events::queue_in(tx, user_id, product, &event, now).await?;
    Ok(())
}

/// Makes organization `name` with `payer_id` as its payer and first member, and its holder
/// ([`crate::organizations`]); writes `organization.created`. Refused when the payer belongs to
/// an organization already, or is a holder.
pub async fn create(
    pool: &Pool,
    name: &str,
    payer_id: i64,
    by: &By<'_>,
    now: i64,
) -> Result<std::result::Result<Organization, Refusal>> {
    let Some(name) = valid_name(name) else {
        return Ok(Err(Refusal::Name));
    };
    let mut tx = db::begin_immediate(pool).await?;
    if is_holder_in(&mut tx, payer_id).await? {
        return Ok(Err(Refusal::Holder));
    }
    if of_user_in(&mut tx, payer_id).await?.is_some() {
        return Ok(Err(Refusal::InOrganization));
    }
    let id = db::next_id(&mut tx, "organizations").await?;
    let holder_id = insert_holder_in(&mut tx, id, &name, by.actor, now).await?;
    sqlx::query(
        "INSERT INTO organizations (id, name, holder_id, payer_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(&name)
    .bind(holder_id)
    .bind(payer_id)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO organization_members (org_id, user_id, joined_at) VALUES (?, ?, ?)")
        .bind(id)
        .bind(payer_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let organization = get_in(&mut tx, id)
        .await?
        .ok_or(Error::InvalidOrganization(
            "the organization cannot be read back",
        ))?;
    audit_in(
        &mut tx,
        payer_id,
        "organization.created",
        &organization,
        by,
        json!({}),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(organization))
}

/// Inserts the holder of organization `id` inside `tx`: a disabled account without a password,
/// named `org-<id>-` and eight random letters and digits, which no sign-up takes. Returns its
/// id.
async fn insert_holder_in(tx: &mut Tx, id: i64, name: &str, actor: Actor, now: i64) -> Result<i64> {
    let via = if actor == Actor::Cli { "cli" } else { "admin" };
    for _ in 0..8 {
        // The generator is dropped before the first await: it is not `Send`.
        let suffix: String = {
            let mut rng = rand::rng();
            (0..8)
                .map(|_| {
                    let alphabet = b"abcdefghjkmnpqrstvwxyz23456789";
                    char::from(alphabet[rng.random_range(0..alphabet.len())])
                })
                .collect()
        };
        let username = format!("org-{id}-{suffix}");
        let taken: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM users WHERE username = ? \
             UNION SELECT 1 FROM retired_usernames WHERE username = ?",
        )
        .bind(&username)
        .bind(&username)
        .fetch_optional(&mut **tx)
        .await?;
        if taken.is_some() {
            continue;
        }
        let holder_id = db::next_id(tx, "users").await?;
        sqlx::query(
            "INSERT INTO users (id, username, display_name, password_hash, enabled, is_admin, \
             created_at, updated_at, created_via) VALUES (?, ?, ?, NULL, 0, 0, ?, ?, ?)",
        )
        .bind(holder_id)
        .bind(&username)
        .bind(name)
        .bind(now)
        .bind(now)
        .bind(via)
        .execute(&mut **tx)
        .await?;
        return Ok(holder_id);
    }
    Err(Error::InvalidOrganization(
        "no free name for the organization's holder",
    ))
}

/// Renames organization `org_id`; writes `organization.renamed` on its payer.
pub async fn rename(
    pool: &Pool,
    org_id: i64,
    name: &str,
    by: &By<'_>,
    now: i64,
) -> Result<std::result::Result<Organization, Refusal>> {
    let Some(name) = valid_name(name) else {
        return Ok(Err(Refusal::Name));
    };
    let mut tx = db::begin_immediate(pool).await?;
    let Some(before) = get_in(&mut tx, org_id).await? else {
        return Err(Error::InvalidOrganization("no such organization"));
    };
    sqlx::query("UPDATE organizations SET name = ?, updated_at = ? WHERE id = ?")
        .bind(&name)
        .bind(now)
        .bind(org_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE users SET display_name = ?, updated_at = ? WHERE id = ?")
        .bind(&name)
        .bind(now)
        .bind(before.holder_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE organization_seat_history SET org_name = ? WHERE org_id = ? AND ended_at IS NULL",
    )
    .bind(&name)
    .bind(org_id)
    .execute(&mut *tx)
    .await?;
    let organization = Organization {
        name,
        updated_at: now,
        ..before.clone()
    };
    audit_in(
        &mut tx,
        organization.payer_id,
        "organization.renamed",
        &organization,
        by,
        json!({ "before": before.name }),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(organization))
}

/// What handing an organization to another payer did ([`set_payer`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandedOver {
    /// The organization afterwards.
    pub organization: Organization,
    /// Its payer before.
    pub before: i64,
    /// The mandates the payer before signed for it, ended by the hand-over (D43), afterwards:
    /// for the payer before to be told.
    pub ended: Vec<crate::mandates::Mandate>,
}

/// Makes `payer_id` the payer of organization `org_id`: a member of it, or an account of no
/// organization, which joins it. The payer before stays a member; the mandates it signed for
/// the organization end. Writes `organization.payer_changed` on both.
pub async fn set_payer(
    pool: &Pool,
    org_id: i64,
    payer_id: i64,
    by: &By<'_>,
    now: i64,
) -> Result<std::result::Result<HandedOver, Refusal>> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(before) = get_in(&mut tx, org_id).await? else {
        return Err(Error::InvalidOrganization("no such organization"));
    };
    if before.payer_id == payer_id {
        return Ok(Ok(HandedOver {
            before: payer_id,
            organization: before,
            ended: Vec::new(),
        }));
    }
    if is_holder_in(&mut tx, payer_id).await? {
        return Ok(Err(Refusal::Holder));
    }
    let joins = match of_user_in(&mut tx, payer_id).await? {
        Some(membership) if membership.organization.id == org_id => false,
        Some(_) => return Ok(Err(Refusal::InOrganization)),
        None => {
            sqlx::query(
                "INSERT INTO organization_members (org_id, user_id, joined_at) VALUES (?, ?, ?)",
            )
            .bind(org_id)
            .bind(payer_id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            true
        }
    };
    sqlx::query("UPDATE organizations SET payer_id = ?, updated_at = ? WHERE id = ?")
        .bind(payer_id)
        .bind(now)
        .bind(org_id)
        .execute(&mut *tx)
        .await?;
    let organization = Organization {
        payer_id,
        updated_at: now,
        ..before.clone()
    };
    if joins {
        let event = Event::MemberJoined {
            organization: org_id,
            name: organization.name.clone(),
            reason: "payer".to_owned(),
        };
        queue_membership_in(&mut tx, &organization, payer_id, &event, now).await?;
    }
    // The payer's mandates end: the new payer signs again (D43).
    let ended = crate::mandates::end_live_in(
        &mut tx,
        before.holder_id,
        crate::mandates::EndReason::PayerChanged,
        by.actor,
        by.client_ip,
        now,
    )
    .await?;
    for user in [before.payer_id, payer_id] {
        audit_in(
            &mut tx,
            user,
            "organization.payer_changed",
            &organization,
            by,
            json!({ "before": before.payer_id, "payer": payer_id }),
            now,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(Ok(HandedOver {
        organization,
        before: before.payer_id,
        ended,
    }))
}

/// Makes an invitation to organization `org_id`, valid for [`INVITE_SECS`]; writes
/// `organization.invited` on its payer.
pub async fn invite(
    pool: &Pool,
    org_id: i64,
    by: &By<'_>,
    now: i64,
) -> Result<std::result::Result<Invitation, Refusal>> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(organization) = get_in(&mut tx, org_id).await? else {
        return Err(Error::InvalidOrganization("no such organization"));
    };
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM organization_invitations \
         WHERE org_id = ? AND used_at IS NULL AND expires_at > ?",
    )
    .bind(org_id)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    if pending >= MAX_PENDING {
        return Ok(Err(Refusal::TooManyInvitations));
    }
    let id = db::next_id(&mut tx, "organization_invitations").await?;
    let mut code = new_code();
    while sqlx::query_scalar::<_, i64>("SELECT 1 FROM organization_invitations WHERE code = ?")
        .bind(&code)
        .fetch_optional(&mut *tx)
        .await?
        .is_some()
    {
        code = new_code();
    }
    let invitation = Invitation {
        id,
        org_id,
        code,
        created_at: now,
        expires_at: now + INVITE_SECS,
        used_by: None,
        used_at: None,
    };
    sqlx::query(
        "INSERT INTO organization_invitations (id, org_id, code, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(invitation.id)
    .bind(org_id)
    .bind(&invitation.code)
    .bind(now)
    .bind(invitation.expires_at)
    .execute(&mut *tx)
    .await?;
    audit_in(
        &mut tx,
        organization.payer_id,
        "organization.invited",
        &organization,
        by,
        json!({ "invitation": id, "expires_at": invitation.expires_at }),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(invitation))
}

/// Withdraws invitation `id` of organization `org_id` that was not accepted. Returns whether
/// there was one.
pub async fn withdraw(pool: &Pool, org_id: i64, id: i64) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let deleted = sqlx::query(
        "DELETE FROM organization_invitations WHERE id = ? AND org_id = ? AND used_at IS NULL",
    )
    .bind(id)
    .bind(org_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(deleted > 0)
}

/// Accepts the invitation of `code` for account `user_id`, which joins its organization; writes
/// `organization.joined` on it.
pub async fn accept(
    pool: &Pool,
    code: &str,
    user_id: i64,
    by: &By<'_>,
    now: i64,
) -> Result<std::result::Result<Organization, Refusal>> {
    let Some(code) = parse_code(code) else {
        return Ok(Err(Refusal::UnknownCode));
    };
    let mut tx = db::begin_immediate(pool).await?;
    let invitation: Option<Invitation> = sqlx::query_as(
        "SELECT id, org_id, code, created_at, expires_at, used_by, used_at \
         FROM organization_invitations WHERE code = ?",
    )
    .bind(&code)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(invitation) = invitation else {
        return Ok(Err(Refusal::UnknownCode));
    };
    if of_user_in(&mut tx, user_id).await?.is_some() {
        return Ok(Err(Refusal::InOrganization));
    }
    if invitation.used_at.is_some() {
        return Ok(Err(Refusal::Used));
    }
    if now >= invitation.expires_at {
        return Ok(Err(Refusal::Expired));
    }
    if is_holder_in(&mut tx, user_id).await? {
        return Ok(Err(Refusal::Holder));
    }
    let Some(organization) = get_in(&mut tx, invitation.org_id).await? else {
        return Ok(Err(Refusal::UnknownCode));
    };
    let taken = sqlx::query(
        "UPDATE organization_invitations SET used_by = ?, used_at = ? WHERE id = ? \
         AND used_at IS NULL",
    )
    .bind(user_id)
    .bind(now)
    .bind(invitation.id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // Another account accepted it meanwhile.
    if taken == 0 {
        return Ok(Err(Refusal::Used));
    }
    sqlx::query("INSERT INTO organization_members (org_id, user_id, joined_at) VALUES (?, ?, ?)")
        .bind(organization.id)
        .bind(user_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    audit_in(
        &mut tx,
        user_id,
        "organization.joined",
        &organization,
        by,
        json!({ "invitation": invitation.id }),
        now,
    )
    .await?;
    let event = Event::MemberJoined {
        organization: organization.id,
        name: organization.name.clone(),
        reason: "invited".to_owned(),
    };
    queue_membership_in(&mut tx, &organization, user_id, &event, now).await?;
    tx.commit().await?;
    Ok(Ok(organization))
}

/// Takes member `user_id` out of its organization (with its seats): it leaves ([`Actor::User`],
/// [`Actor::MiniProgram`]: `organization.left`) or the payer or an admin removes it
/// (`organization.removed`). The payer cannot leave.
pub async fn leave(
    pool: &Pool,
    org_id: i64,
    user_id: i64,
    by: &By<'_>,
    removed: bool,
    now: i64,
) -> Result<std::result::Result<Organization, Refusal>> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(organization) = get_in(&mut tx, org_id).await? else {
        return Ok(Err(Refusal::NotMember));
    };
    if organization.payer_id == user_id {
        return Ok(Err(Refusal::Payer));
    }
    let seats: Vec<Text> = sqlx::query_scalar(
        "SELECT product FROM organization_seats WHERE org_id = ? AND user_id = ?",
    )
    .bind(org_id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    let deleted = sqlx::query("DELETE FROM organization_members WHERE org_id = ? AND user_id = ?")
        .bind(org_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if deleted == 0 {
        return Ok(Err(Refusal::NotMember));
    }
    let (kind, end) = if removed {
        ("organization.removed", SeatEnd::Removed)
    } else {
        ("organization.left", SeatEnd::Left)
    };
    let seats: Vec<String> = seats.into_iter().map(|product| product.0).collect();
    for product in &seats {
        end_seat_in(&mut tx, &organization, product, user_id, end, now, now).await?;
    }
    postpaid_ended_in(&mut tx, &organization, &[user_id], None, now).await?;
    let event = Event::MemberLeft {
        organization: org_id,
        name: organization.name.clone(),
        reason: end.as_str().to_owned(),
    };
    queue_membership_in(&mut tx, &organization, user_id, &event, now).await?;
    audit_in(
        &mut tx,
        user_id,
        kind,
        &organization,
        by,
        json!({ "seats": seats }),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(organization))
}

/// Dissolves organization `org_id`: its members leave, and its holder is deleted like an
/// account (its time ends unrefunded, its orders, refunds and bills stay anonymized for the
/// books, D25; credits left are forfeited, open usage not billed). Refused while one of its
/// bills is to be paid. Writes `organization.dissolved` on the payer.
pub async fn dissolve(
    pool: &Pool,
    org_id: i64,
    by: &By<'_>,
    now: i64,
) -> Result<std::result::Result<Organization, Refusal>> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(organization) = get_in(&mut tx, org_id).await? else {
        return Err(Error::InvalidOrganization("no such organization"));
    };
    let unpaid: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM bills WHERE user_id = ? AND state IN ('issued', 'overdue')",
    )
    .bind(organization.holder_id)
    .fetch_one(&mut *tx)
    .await?;
    if unpaid > 0 {
        return Ok(Err(Refusal::UnpaidBill));
    }
    // Its seats end and its members leave, told to the plugins of what it held, before the
    // holder and its entitlements go.
    let seats: Vec<(Text, i64)> = sqlx::query_as(
        "SELECT product, user_id FROM organization_seats WHERE org_id = ? \
         ORDER BY product, user_id",
    )
    .bind(org_id)
    .fetch_all(&mut *tx)
    .await?;
    for (product, user_id) in seats {
        end_seat_in(
            &mut tx,
            &organization,
            &product.0,
            user_id,
            SeatEnd::Dissolved,
            now,
            now,
        )
        .await?;
    }
    let member_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT user_id FROM organization_members WHERE org_id = ? ORDER BY user_id",
    )
    .bind(org_id)
    .fetch_all(&mut *tx)
    .await?;
    let event = Event::MemberLeft {
        organization: org_id,
        name: organization.name.clone(),
        reason: SeatEnd::Dissolved.as_str().to_owned(),
    };
    for user_id in &member_ids {
        queue_membership_in(&mut tx, &organization, *user_id, &event, now).await?;
    }
    postpaid_ended_in(&mut tx, &organization, &member_ids, None, now).await?;
    let members = i64::try_from(member_ids.len()).unwrap_or(i64::MAX);
    sqlx::query("DELETE FROM organizations WHERE id = ?")
        .bind(org_id)
        .execute(&mut *tx)
        .await?;
    let holder = organization.holder_id;
    crate::mandates::end_all_in(&mut tx, holder, now).await?;
    crate::credits::forfeit_in(&mut tx, holder, now).await?;
    crate::bills::void_open_in(&mut tx, holder, now).await?;
    crate::orders::anonymize_in(&mut tx, holder).await?;
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(holder)
        .execute(&mut *tx)
        .await?;
    audit_in(
        &mut tx,
        organization.payer_id,
        "organization.dissolved",
        &organization,
        by,
        json!({ "members": members }),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(organization))
}

/// Assigns a seat of `product` of organization `org_id` to member `user_id` at `now`; writes
/// `organization.seat_assigned` on the member. Refused for a product not sold to
/// organizations, one the organization holds no running entitlement of, when every seat is
/// assigned, or when the member has one already.
pub async fn assign(
    pool: &Pool,
    products: &Products,
    org_id: i64,
    product: &str,
    user_id: i64,
    by: &By<'_>,
    now: i64,
) -> Result<std::result::Result<(), Refusal>> {
    let Some(config) = products.find(product).filter(|p| p.organizations) else {
        return Ok(Err(Refusal::NotForOrganizations));
    };
    let mut tx = db::begin_immediate(pool).await?;
    let Some(organization) = get_in(&mut tx, org_id).await? else {
        return Err(Error::InvalidOrganization("no such organization"));
    };
    let member: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM organization_members WHERE org_id = ? AND user_id = ?")
            .bind(org_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if member.is_none() {
        return Ok(Err(Refusal::NotMember));
    }
    let entitlement =
        entitlements::get_in(&mut tx, Some(config), organization.holder_id, product, now)
            .await?
            .filter(|entitlement| entitlement.is_active(now, 0));
    let Some(entitlement) = entitlement else {
        return Ok(Err(Refusal::NotHeld));
    };
    let assigned: Vec<i64> = sqlx::query_scalar(
        "SELECT user_id FROM organization_seats WHERE org_id = ? AND product = ?",
    )
    .bind(org_id)
    .bind(product)
    .fetch_all(&mut *tx)
    .await?;
    if assigned.contains(&user_id) {
        return Ok(Err(Refusal::Assigned));
    }
    if i64::try_from(assigned.len()).unwrap_or(i64::MAX) >= entitlement.seats {
        return Ok(Err(Refusal::NoSeat));
    }
    sqlx::query(
        "INSERT INTO organization_seats (org_id, product, user_id, assigned_at) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(org_id)
    .bind(product)
    .bind(user_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    entitlements::ensure_in(&mut tx, config, user_id, &entitlement, now).await?;
    open_seat_in(
        &mut tx,
        &organization,
        product,
        &entitlement.tier,
        user_id,
        "assigned",
        now,
    )
    .await?;
    audit_in(
        &mut tx,
        user_id,
        "organization.seat_assigned",
        &organization,
        by,
        json!({ "product": product, "tier": entitlement.tier }),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(()))
}

/// Takes the seat of `product` of organization `org_id` back from member `user_id`; writes
/// `organization.seat_removed` on it and ends its period ([`SeatEnd::TakenBack`]). Returns
/// whether it had one.
pub async fn unassign(
    pool: &Pool,
    org_id: i64,
    product: &str,
    user_id: i64,
    by: &By<'_>,
    now: i64,
) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(organization) = get_in(&mut tx, org_id).await? else {
        return Ok(false);
    };
    let deleted = sqlx::query(
        "DELETE FROM organization_seats WHERE org_id = ? AND product = ? AND user_id = ?",
    )
    .bind(org_id)
    .bind(product)
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if deleted > 0 {
        end_seat_in(
            &mut tx,
            &organization,
            product,
            user_id,
            SeatEnd::TakenBack,
            now,
            now,
        )
        .await?;
        audit_in(
            &mut tx,
            user_id,
            "organization.seat_removed",
            &organization,
            by,
            json!({ "product": product }),
            now,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(deleted > 0)
}

/// Frees the seats organizations assigned beyond the seats their entitlements have at `now`
/// (add-on seats that ended, a tier with fewer seats): the latest assignments go first, each
/// audited `organization.seat_removed` by the server, its period ended as
/// [`SeatEnd::Reduced`]. Assignments of an entitlement that lapsed stay, to count again when it
/// is renewed ([`follow`]). Returns how many seats were freed.
pub async fn trim(pool: &Pool, products: &Products, now: i64) -> Result<usize> {
    let groups: Vec<(i64, Text, i64)> = sqlx::query_as(
        "SELECT org_id, product, COUNT(*) FROM organization_seats GROUP BY org_id, product",
    )
    .fetch_all(pool)
    .await?;
    let mut freed = 0;
    for (org_id, product, count) in groups {
        let Some(organization) = get(pool, org_id).await? else {
            continue;
        };
        // A lapsed entitlement's assignments stay, to count again when it is renewed: its
        // add-on seats ended with its period, so its seats say nothing of them.
        let Some(entitlement) =
            entitlements::get(pool, products, organization.holder_id, &product, now)
                .await?
                .filter(|entitlement| entitlement.is_active(now, 0))
        else {
            continue;
        };
        if count <= entitlement.seats {
            continue;
        }
        let mut tx = db::begin_immediate(pool).await?;
        // Counted again under the lock: a seat may have been freed meanwhile.
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM organization_seats WHERE org_id = ? AND product = ?",
        )
        .bind(org_id)
        .bind(&product.0)
        .fetch_one(&mut *tx)
        .await?;
        let over: Vec<i64> = sqlx::query_scalar(
            "SELECT user_id FROM organization_seats WHERE org_id = ? AND product = ? \
             ORDER BY assigned_at DESC, user_id DESC LIMIT ?",
        )
        .bind(org_id)
        .bind(&product.0)
        .bind((count - entitlement.seats).max(0))
        .fetch_all(&mut *tx)
        .await?;
        for user_id in over {
            sqlx::query(
                "DELETE FROM organization_seats WHERE org_id = ? AND product = ? AND user_id = ?",
            )
            .bind(org_id)
            .bind(&product.0)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
            end_seat_in(
                &mut tx,
                &organization,
                &product.0,
                user_id,
                SeatEnd::Reduced,
                now,
                now,
            )
            .await?;
            audit_in(
                &mut tx,
                user_id,
                "organization.seat_removed",
                &organization,
                &By::from(Actor::Server),
                json!({ "product": product.0, "seats": entitlement.seats }),
                now,
            )
            .await?;
            freed += 1;
        }
        tx.commit().await?;
    }
    // Invitations that ended a month ago go.
    let mut tx = db::begin_immediate(pool).await?;
    sqlx::query("DELETE FROM organization_invitations WHERE used_at IS NULL AND expires_at < ?")
        .bind(now - 30 * 24 * 60 * 60)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(freed)
}

/// What [`follow`] changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Followed {
    /// Seats whose period ended because their organization's entitlement is no longer active.
    pub lapsed: usize,
    /// Seats still assigned whose period started again because the entitlement is active again.
    pub renewed: usize,
}

/// Keeps the history of seats in step with the organizations' entitlements at `now`: the
/// running period of a seat whose organization's entitlement is no longer active ends
/// ([`SeatEnd::Lapsed`], at the end of the time paid), and a seat still assigned whose
/// entitlement is active again starts a new one (`seat.assigned` with `renewed`). A period
/// follows a change of tier. Run with [`trim`] by the server's job of service grants.
pub async fn follow(pool: &Pool, products: &Products, now: i64) -> Result<Followed> {
    type Row = (i64, Text, i64, Option<i64>, Option<Text>);
    /// The seats of one organization's product: each member with the tier of its running
    /// period, if one runs.
    type Group = ((i64, String), Vec<(i64, Option<String>)>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT s.org_id, s.product, s.user_id, h.id, h.tier FROM organization_seats s \
         LEFT JOIN organization_seat_history h ON h.org_id = s.org_id \
         AND h.product = s.product AND h.user_id = s.user_id AND h.ended_at IS NULL \
         ORDER BY s.org_id, s.product, s.user_id",
    )
    .fetch_all(pool)
    .await?;
    let mut followed = Followed::default();
    let mut groups: Vec<Group> = Vec::new();
    for (org_id, product, user_id, open, tier) in rows {
        let seat = (user_id, open.and(tier).map(|tier| tier.0));
        match groups.last_mut() {
            Some((key, seats)) if key.0 == org_id && key.1 == product.0 => seats.push(seat),
            _ => groups.push(((org_id, product.0), vec![seat])),
        }
    }
    for ((org_id, product), seats) in groups {
        let Some(organization) = get(pool, org_id).await? else {
            continue;
        };
        let entitlement =
            entitlements::get(pool, products, organization.holder_id, &product, now).await?;
        let active = entitlement
            .as_ref()
            .filter(|entitlement| entitlement.is_active(now, 0));
        let changes = seats.iter().any(|(_, open)| match (open, active) {
            (Some(tier), Some(active)) => *tier != active.tier,
            (None, None) => false,
            _ => true,
        });
        if !changes {
            continue;
        }
        let mut tx = db::begin_immediate(pool).await?;
        // Read again under the lock: a seat may have been taken back meanwhile.
        let current: Vec<(i64, Option<i64>, Option<Text>)> = sqlx::query_as(
            "SELECT s.user_id, h.id, h.tier FROM organization_seats s \
             LEFT JOIN organization_seat_history h ON h.org_id = s.org_id \
             AND h.product = s.product AND h.user_id = s.user_id AND h.ended_at IS NULL \
             WHERE s.org_id = ? AND s.product = ? ORDER BY s.user_id",
        )
        .bind(org_id)
        .bind(&product)
        .fetch_all(&mut *tx)
        .await?;
        for (user_id, open, tier) in current {
            match (open.zip(tier), active) {
                (Some((id, tier)), Some(active)) if tier.0 != active.tier => {
                    sqlx::query("UPDATE organization_seat_history SET tier = ? WHERE id = ?")
                        .bind(&active.tier)
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                }
                (Some(_), None) => {
                    // It ended when the time paid did, as far as that is known.
                    let at = entitlement
                        .as_ref()
                        .map_or(now, |entitlement| entitlement.paid_until.min(now));
                    end_seat_in(
                        &mut tx,
                        &organization,
                        &product,
                        user_id,
                        SeatEnd::Lapsed,
                        at,
                        now,
                    )
                    .await?;
                    followed.lapsed += 1;
                }
                (None, Some(active)) => {
                    open_seat_in(
                        &mut tx,
                        &organization,
                        &product,
                        &active.tier,
                        user_id,
                        "renewed",
                        now,
                    )
                    .await?;
                    followed.renewed += 1;
                }
                _ => {}
            }
        }
        tx.commit().await?;
    }
    Ok(followed)
}

/// The history of the seats of organization `org_id`, the latest first, at most `limit`.
pub async fn seat_history(pool: &Pool, org_id: i64, limit: i64) -> Result<Vec<SeatPeriod>> {
    let rows: Vec<SeatPeriodRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PERIOD_COLUMNS} FROM organization_seat_history h \
         JOIN users u ON u.id = h.user_id WHERE h.org_id = ? \
         ORDER BY h.started_at DESC, h.id DESC LIMIT ?"
    )))
    .bind(org_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(SeatPeriod::from).collect())
}

/// The history of the seats account `user_id` held, in any organization, the latest first, at
/// most `limit`.
pub async fn seat_history_of(pool: &Pool, user_id: i64, limit: i64) -> Result<Vec<SeatPeriod>> {
    let rows: Vec<SeatPeriodRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PERIOD_COLUMNS} FROM organization_seat_history h \
         JOIN users u ON u.id = h.user_id WHERE h.user_id = ? \
         ORDER BY h.started_at DESC, h.id DESC LIMIT ?"
    )))
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(SeatPeriod::from).collect())
}

/// The seats that ended whose members are to be told by mail at `now`, the earliest first, at
/// most `limit`: every [`SeatEnd`] but [`SeatEnd::Left`], within [`SEAT_NOTICE_SECS`] of its
/// end. Older ones are dropped untold. [`seat_noticed`] records one once it was sent.
pub async fn seat_notices(pool: &Pool, now: i64, limit: i64) -> Result<Vec<SeatNotice>> {
    let mut tx = db::begin_immediate(pool).await?;
    sqlx::query(
        "UPDATE organization_seat_history SET notice_due = 0 \
         WHERE notice_due = 1 AND ended_at < ?",
    )
    .bind(now.saturating_sub(SEAT_NOTICE_SECS))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let rows: Vec<SeatPeriodRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PERIOD_COLUMNS} FROM organization_seat_history h \
         JOIN users u ON u.id = h.user_id WHERE h.notice_due = 1 \
         ORDER BY h.ended_at, h.id LIMIT ?"
    )))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(SeatPeriod::from)
        .filter_map(|period| {
            let (ended_at, end) = period.ended?;
            Some(SeatNotice {
                period,
                end,
                ended_at,
            })
        })
        .collect())
}

/// Records that the member of the seat period `id` was told that it ended (or that there is
/// nobody to tell).
pub async fn seat_noticed(pool: &Pool, id: i64) -> Result<()> {
    let mut tx = db::begin_immediate(pool).await?;
    sqlx::query("UPDATE organization_seat_history SET notice_due = 0 WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// The products organizations may hold, in the configuration's order.
pub fn offered(products: &Products) -> impl Iterator<Item = &Product> {
    products.iter().filter(|product| product.organizations)
}

/// The client address of an account's own request, for [`By`].
pub fn by_account(actor: Actor, client_ip: Option<IpAddr>) -> By<'static> {
    By {
        actor,
        client_ip,
        admin: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_parse_as_people_type_them() {
        let code = new_code();
        assert_eq!(code.len(), CODE_LEN);
        assert_eq!(parse_code(&code).as_deref(), Some(code.as_str()));
        assert_eq!(
            parse_code(&format_code(&code).to_lowercase()).as_deref(),
            Some(code.as_str())
        );
        assert_eq!(
            parse_code("abcd efgh jkmo").as_deref(),
            Some("ABCDEFGHJKM0")
        );
        assert_eq!(format_code("ABCDEFGHJKMN"), "ABCD-EFGH-JKMN");
        assert_eq!(parse_code("ABCDEFGHJKM"), None);
        assert_eq!(parse_code("ABCDEFGHJKMNP"), None);
        assert_eq!(parse_code("ABCDEFGHJKMU"), None);
    }

    #[test]
    fn names_are_trimmed_and_bounded() {
        assert_eq!(valid_name("  Team A ").as_deref(), Some("Team A"));
        assert_eq!(valid_name("   "), None);
        assert_eq!(
            valid_name(&"x".repeat(MAX_NAME_CHARS)).map(|n| n.len()),
            Some(64)
        );
        assert_eq!(valid_name(&"x".repeat(MAX_NAME_CHARS + 1)), None);
        assert_eq!(valid_name("a\nb"), None);
        assert_eq!(valid_name("团队").as_deref(), Some("团队"));
    }
}
