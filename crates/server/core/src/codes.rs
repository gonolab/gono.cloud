//! Activation codes (`docs/account-api.md`, "Activation codes").
//!
//! - **A code** is 20 characters of Crockford's base32 (100 random bits), shown in groups of
//!   five: `XXXXX-XXXXX-XXXXX-XXXXX`. Typing is forgiving ([`Code::parse`]): case, hyphens,
//!   spaces and full-width characters do not matter, and `I`, `L` and `O` are read as `1`, `1`
//!   and `0`. The database keeps only the SHA-256 digest of a code's canonical form, so it never
//!   holds a usable code: a code is shown once, when its batch is made ([`create`]).
//! - **A batch** is a set of codes made together, each granting the batch's plan of its
//!   product once (by the plan's ID, looked up when a code is redeemed). Codes never expire, and an unredeemed code is bound to no account, so it may
//!   be given away. An admin can disable a batch ([`set_disabled`]): its unredeemed codes are
//!   then refused like codes that do not exist.
//! - **Redeeming** ([`redeem`]) marks the code used and grants its plan to the account in one
//!   write transaction, as a grant with `source = code` and the batch's name as `source_ref`;
//!   the grant writes `entitlement.granted` ([`crate::entitlements::grant_in`]). A code whose
//!   plan the configuration no longer has is refused like a code of a disabled batch, and stays
//!   unredeemed. How often an account or an address may fail is the caller's to limit.
//! - **The product's plugin** decides first, outside the transaction ([`crate::hooks`]): it may
//!   refuse a valid code or change what it grants (`redeem`), and adjusts the grant as any other
//!   (`adjust-grant`). Text that is no code of the engine may be a code of a plugin's own, such
//!   as a partner's: [`redeem_foreign`] asks the plugins (`redeem-foreign`).

use std::{collections::HashSet, fmt, net::IpAddr};

use rand::RngExt as _;
use sqlx::FromRow;

use crate::{
    audit::Actor,
    db::{self, Pool},
    entitlements::{self, Entitlement, Grant, NewGrant, Source},
    error::{Error, Result},
    hooks::{self, Adjust, CodeInfo},
    products::{Product, Products},
};

/// Characters of a code.
pub const CODE_LEN: usize = 20;

/// The most codes a batch may have.
pub const MAX_BATCH_SIZE: u32 = 10_000;

/// Crockford's base32: digits and upper-case letters without I, L, O and U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Codes inserted per statement when a batch is made.
const INSERT_CHUNK: usize = 400;

/// An activation code in its canonical form: [`CODE_LEN`] characters of [`ALPHABET`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Code(String);

impl Code {
    /// A new random code.
    pub fn generate() -> Self {
        let mut rng = rand::rng();
        Self(
            (0..CODE_LEN)
                .map(|_| char::from(ALPHABET[rng.random_range(0..ALPHABET.len())]))
                .collect(),
        )
    }

    /// The code `input` names, as a person types or pastes it: hyphens, white space and the
    /// case are ignored, full-width characters read as their ASCII forms, and `I`, `L` and `O`
    /// as `1`, `1` and `0`. `None` unless exactly [`CODE_LEN`] characters of the alphabet
    /// remain.
    pub fn parse(input: &str) -> Option<Self> {
        let mut canonical = String::with_capacity(CODE_LEN);
        for c in input.chars() {
            // Full-width ASCII (U+FF01 to U+FF5E), as Chinese input methods type it.
            let c = match u32::from(c) {
                full @ 0xFF01..=0xFF5E => char::from_u32(full - 0xFEE0)?,
                // The ideographic space.
                0x3000 => ' ',
                _ => c,
            };
            if c.is_whitespace() || c == '-' {
                continue;
            }
            let c = match c.to_ascii_uppercase() {
                'I' | 'L' => '1',
                'O' => '0',
                c => c,
            };
            if !c.is_ascii() || !ALPHABET.contains(&(c as u8)) {
                return None;
            }
            if canonical.len() == CODE_LEN {
                return None;
            }
            canonical.push(c);
        }
        (canonical.len() == CODE_LEN).then_some(Self(canonical))
    }

    /// The canonical form, without hyphens.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The form people see: groups of five joined by hyphens.
    pub fn grouped(&self) -> String {
        let mut grouped = String::with_capacity(CODE_LEN + CODE_LEN / 5);
        for (index, c) in self.0.chars().enumerate() {
            if index > 0 && index % 5 == 0 {
                grouped.push('-');
            }
            grouped.push(c);
        }
        grouped
    }

    /// What the database keeps of it.
    fn digest(&self) -> [u8; 32] {
        crate::secret::digest(&self.0)
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.grouped())
    }
}

impl fmt::Debug for Code {
    /// Never the code itself: it grants a subscription to whoever types it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Code(…)")
    }
}

/// Whether `name` is a valid batch name: `[a-z0-9][a-z0-9._-]{0,63}`.
pub fn is_batch_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// Whether codes may grant `product`: a licence-only product of `products`. Remote products
/// have no entitlements to sell.
pub fn is_code_product(products: &Products, product: &str) -> bool {
    products.licence_only_product(product).is_some()
}

/// A batch of codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    /// Row id; later batches have larger ids.
    pub id: i64,
    /// Its name, the `source_ref` of the grants its codes make.
    pub name: String,
    /// The product its codes grant.
    pub product: String,
    /// The plan each of its codes grants, by its ID.
    pub plan: String,
    /// How many codes it has.
    pub size: i64,
    /// How many of them were redeemed.
    pub redeemed: i64,
    /// Who made it ([`Actor::as_str`]).
    pub created_by: String,
    /// When it was made.
    pub created_at: i64,
    /// Since when it is disabled, if it is.
    pub disabled_at: Option<i64>,
}

#[derive(FromRow)]
struct BatchRow {
    id: i64,
    name: String,
    product: String,
    plan: String,
    size: i64,
    redeemed: i64,
    created_by: String,
    created_at: i64,
    disabled_at: Option<i64>,
}

impl From<BatchRow> for Batch {
    fn from(row: BatchRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            product: row.product,
            plan: row.plan,
            size: row.size,
            redeemed: row.redeemed,
            created_by: row.created_by,
            created_at: row.created_at,
            disabled_at: row.disabled_at,
        }
    }
}

/// The columns of [`BatchRow`] from `code_batches b`, with the count of redeemed codes.
const BATCH_COLUMNS: &str = "b.id, b.name, b.product, b.plan, b.size, \
     (SELECT COUNT(*) FROM codes c WHERE c.batch_id = b.id AND c.redeemed_at IS NOT NULL) \
     AS redeemed, b.created_by, b.created_at, b.disabled_at";

/// A batch to make.
#[derive(Debug, Clone)]
pub struct NewBatch<'a> {
    /// Its name ([`is_batch_name`]), which must be new.
    pub name: &'a str,
    /// The product its codes grant ([`is_code_product`]).
    pub product: &'a str,
    /// The plan each code grants: one of the product's.
    pub plan: &'a str,
    /// How many codes (1 to [`MAX_BATCH_SIZE`]).
    pub size: u32,
    /// Who makes it.
    pub actor: Actor,
}

/// Makes the batch `new` of a product of `products` and its codes, which are returned this
/// once: the database keeps only their digests.
pub async fn create(
    pool: &Pool,
    products: &Products,
    new: &NewBatch<'_>,
    now: i64,
) -> Result<(Batch, Vec<Code>)> {
    let mut tx = db::begin_immediate(pool).await?;
    let codes = create_in(&mut tx, products, new, None, now).await?;
    tx.commit().await?;
    let batch = find(pool, new.name)
        .await?
        .ok_or(Error::InvalidBatch("the new batch cannot be read back"))?;
    Ok((batch, codes))
}

/// Codes bought to give away: the order that bought them and its buyer, who may see them on
/// the order's page, so they are kept as they are too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gift {
    /// The order.
    pub order_id: i64,
    /// The buyer.
    pub owner_id: i64,
}

/// Makes the batch `new` inside `tx` (see [`create`]); a batch of `gift` keeps its codes.
pub(crate) async fn create_in(
    tx: &mut db::Tx,
    products: &Products,
    new: &NewBatch<'_>,
    gift: Option<Gift>,
    now: i64,
) -> Result<Vec<Code>> {
    if !is_batch_name(new.name) {
        return Err(Error::InvalidBatch(
            "the name must be 1 to 64 of a-z, 0-9, '.', '_' and '-', starting with a letter or \
             digit",
        ));
    }
    let Some(product) = products.licence_only_product(new.product) else {
        return Err(Error::InvalidBatch(
            "codes grant licence-only products of the configuration",
        ));
    };
    match product.plan(new.plan) {
        None => return Err(Error::InvalidBatch("the plan is not one of the product's")),
        // Credits are bought: a code grants time.
        Some(plan) if plan.credits => {
            return Err(Error::InvalidBatch("codes grant time, not a credits plan"));
        }
        Some(_) => {}
    }
    if !(1..=MAX_BATCH_SIZE).contains(&new.size) {
        return Err(Error::InvalidBatch("a batch has 1 to 10000 codes"));
    }
    // Distinct within the batch; a collision with another batch's code (one in 2^100) fails
    // the insert, and nothing is made.
    let mut digests = HashSet::with_capacity(new.size as usize);
    let mut codes = Vec::with_capacity(new.size as usize);
    while codes.len() < new.size as usize {
        let code = Code::generate();
        if digests.insert(code.digest()) {
            codes.push(code);
        }
    }

    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM code_batches WHERE name = ?")
        .bind(new.name)
        .fetch_optional(&mut **tx)
        .await?;
    if exists.is_some() {
        return Err(Error::InvalidBatch("a batch of this name exists"));
    }
    let id = db::next_id(tx, "code_batches").await?;
    sqlx::query(
        "INSERT INTO code_batches (id, name, product, plan, size, created_by, created_at, \
         order_id, owner_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(new.name)
    .bind(new.product)
    .bind(new.plan)
    .bind(i64::from(new.size))
    .bind(new.actor.as_str())
    .bind(now)
    .bind(gift.map(|gift| gift.order_id))
    .bind(gift.map(|gift| gift.owner_id))
    .execute(&mut **tx)
    .await?;
    for chunk in codes.chunks(INSERT_CHUNK) {
        let values = vec!["(?, ?, ?)"; chunk.len()].join(", ");
        let sql = format!("INSERT INTO codes (digest, batch_id, code) VALUES {values}");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for code in chunk {
            query = query
                .bind(code.digest().to_vec())
                .bind(id)
                .bind(gift.map(|_| code.as_str().to_owned()));
        }
        query.execute(&mut **tx).await?;
    }
    Ok(codes)
}

/// A code bought to give away, as its order's page shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct GiftCode {
    /// The code, grouped for people ([`Code::grouped`]).
    pub code: String,
    /// When it was redeemed, if it was.
    pub redeemed_at: Option<i64>,
}

impl fmt::Debug for GiftCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GiftCode")
            .field("redeemed_at", &self.redeemed_at)
            .finish_non_exhaustive()
    }
}

/// The codes order `order_id` bought, in a stable order, and whether their batch is
/// disabled (by a refund).
pub async fn of_order(pool: &Pool, order_id: i64) -> Result<(Vec<GiftCode>, bool)> {
    let rows: Vec<(Option<String>, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT c.code, c.redeemed_at, b.disabled_at FROM codes c \
         JOIN code_batches b ON b.id = c.batch_id WHERE b.order_id = ? ORDER BY c.digest",
    )
    .bind(order_id)
    .fetch_all(pool)
    .await?;
    let disabled = rows.iter().any(|(_, _, disabled)| disabled.is_some());
    let codes = rows
        .into_iter()
        .filter_map(|(code, redeemed_at, _)| {
            let code = Code::parse(&code?)?;
            Some(GiftCode {
                code: code.grouped(),
                redeemed_at,
            })
        })
        .collect();
    Ok((codes, disabled))
}

/// How many codes bought by `owner_id` are not redeemed, by product (for the deletion page).
pub async fn unredeemed_gifts(pool: &Pool, owner_id: i64) -> Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as(
        "SELECT b.product, COUNT(*) FROM codes c JOIN code_batches b ON b.id = c.batch_id \
         WHERE b.owner_id = ? AND b.disabled_at IS NULL AND c.redeemed_at IS NULL \
         GROUP BY b.product ORDER BY b.product",
    )
    .bind(owner_id)
    .fetch_all(pool)
    .await?)
}

/// Disables the codes order `order_id` bought inside `tx` (a refund): those not redeemed are
/// refused from now on.
pub(crate) async fn disable_gift_in(tx: &mut db::Tx, order_id: i64, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE code_batches SET disabled_at = ? WHERE order_id = ? AND disabled_at IS NULL",
    )
    .bind(now)
    .bind(order_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Every batch, latest first.
pub async fn list(pool: &Pool) -> Result<Vec<Batch>> {
    let rows: Vec<BatchRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BATCH_COLUMNS} FROM code_batches b ORDER BY b.id DESC"
    )))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Batch::from).collect())
}

/// The batch named `name`.
pub async fn find(pool: &Pool, name: &str) -> Result<Option<Batch>> {
    let row: Option<BatchRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BATCH_COLUMNS} FROM code_batches b WHERE b.name = ?"
    )))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(Batch::from))
}

/// Disables the batch `name` (its unredeemed codes are refused from now on) or enables it
/// again. Changes nothing if it already is. `None` if there is no such batch.
pub async fn set_disabled(
    pool: &Pool,
    name: &str,
    disabled: bool,
    now: i64,
) -> Result<Option<Batch>> {
    let sql = if disabled {
        "UPDATE code_batches SET disabled_at = ? WHERE name = ? AND disabled_at IS NULL"
    } else {
        "UPDATE code_batches SET disabled_at = NULL WHERE name = ? AND disabled_at IS NOT NULL"
    };
    let mut query = sqlx::query(sql);
    if disabled {
        query = query.bind(now);
    }
    query.bind(name).execute(pool).await?;
    find(pool, name).await
}

/// What the server knows of a code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeStatus {
    /// Its batch.
    pub batch: Batch,
    /// When it was redeemed, if it was.
    pub redeemed_at: Option<i64>,
    /// The account that redeemed it, while that account exists.
    pub redeemed_by: Option<i64>,
}

/// The status of `code`, `None` if no batch has it.
pub async fn look_up(pool: &Pool, code: &Code) -> Result<Option<CodeStatus>> {
    let row: Option<(i64, Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT batch_id, redeemed_by, redeemed_at FROM codes WHERE digest = ?")
            .bind(&code.digest()[..])
            .fetch_optional(pool)
            .await?;
    let Some((batch_id, redeemed_by, redeemed_at)) = row else {
        return Ok(None);
    };
    let batch: BatchRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BATCH_COLUMNS} FROM code_batches b WHERE b.id = ?"
    )))
    .bind(batch_id)
    .fetch_one(pool)
    .await?;
    Ok(Some(CodeStatus {
        batch: batch.into(),
        redeemed_at,
        redeemed_by,
    }))
}

/// What [`redeem`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redeemed {
    /// The code was the account's to redeem: its plan was granted.
    Granted {
        /// The code's batch.
        batch: String,
        /// The entitlement afterwards (boxed: the other answers are small).
        entitlement: Box<Entitlement>,
        /// The grant it made.
        grant: Box<Grant>,
    },
    /// No batch has the code.
    Unknown,
    /// The code's batch is disabled, or its plan is no longer in the configuration, and the
    /// code was not redeemed.
    Disabled,
    /// The code was redeemed before.
    Used {
        /// By this account.
        by_this_account: bool,
    },
    /// The product's plugin refused the code (`redeem`, `redeem-foreign`), with its reason; a
    /// code of the engine stays unredeemed.
    Refused(hooks::Refusal),
}

/// Who redeems a code: the actor the audit log names, and the language of the page it is
/// redeemed on (`en` or `zh`), which the product's plugin answers a refusal in. A bare
/// [`Actor`] redeems in Chinese from the mini program, in English otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redeemer {
    /// Who redeems.
    pub actor: Actor,
    /// `en` or `zh`.
    pub language: String,
}

impl From<Actor> for Redeemer {
    fn from(actor: Actor) -> Self {
        let language = if actor == Actor::MiniProgram {
            "zh"
        } else {
            "en"
        };
        Self {
            actor,
            language: language.to_owned(),
        }
    }
}

/// Redeems `code` for account `user_id`: marks it used and grants its batch's plan of its
/// product (looked up in `products`), in one write transaction, so that a code is never
/// redeemed twice.
pub async fn redeem(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    code: &Code,
    by: impl Into<Redeemer>,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Redeemed> {
    let Redeemer { actor, language } = by.into();
    let digest = code.digest();
    let adjust = match decide(pool, products, user_id, code, &language, now).await? {
        Decided::Refused(refusal) => return Ok(Redeemed::Refused(refusal)),
        Decided::Grant(adjust) => adjust,
    };
    let mut tx = db::begin_immediate(pool).await?;
    let row: Option<(i64, Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT batch_id, redeemed_by, redeemed_at FROM codes WHERE digest = ?")
            .bind(&digest[..])
            .fetch_optional(&mut *tx)
            .await?;
    let Some((batch_id, redeemed_by, redeemed_at)) = row else {
        return Ok(Redeemed::Unknown);
    };
    if redeemed_at.is_some() {
        return Ok(Redeemed::Used {
            by_this_account: redeemed_by == Some(user_id),
        });
    }
    let batch: BatchRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BATCH_COLUMNS} FROM code_batches b WHERE b.id = ?"
    )))
    .bind(batch_id)
    .fetch_one(&mut *tx)
    .await?;
    let batch = Batch::from(batch);
    if batch.disabled_at.is_some() {
        return Ok(Redeemed::Disabled);
    }
    // A plan the configuration dropped: the code waits, unredeemed, until it comes back.
    let Some((product, plan)) = products.plan(&batch.product, &batch.plan) else {
        return Ok(Redeemed::Disabled);
    };
    sqlx::query(
        "UPDATE codes SET redeemed_by = ?, redeemed_at = ? \
         WHERE digest = ? AND redeemed_at IS NULL",
    )
    .bind(user_id)
    .bind(now)
    .bind(&digest[..])
    .execute(&mut *tx)
    .await?;
    // What the plugin decided holds for the batch it was asked about.
    let adjust = adjust
        .as_ref()
        .filter(|(batch_id, _)| *batch_id == batch.id)
        .map(|(_, adjust)| adjust);
    let (entitlement, grant) = entitlements::grant_in(
        &mut tx,
        user_id,
        &NewGrant {
            source_ref: &batch.name,
            client_ip,
            adjust,
            ..NewGrant::of(product, plan, Source::Code, actor)
        },
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Redeemed::Granted {
        batch: batch.name,
        entitlement: Box::new(entitlement),
        grant: Box::new(grant),
    })
}

/// What the product's plugin decided about a code.
enum Decided {
    /// Grant it, adjusted as the plugin wants for that batch, if it was asked.
    Grant(Option<(i64, Adjust)>),
    /// Refused.
    Refused(hooks::Refusal),
}

/// Asks the plugin of `code`'s product, if `code` is a valid unused code of a batch whose plugin
/// exports `redeem` or `adjust-grant`: `redeem` first (it may refuse, or change the grant),
/// then `adjust-grant`. Outside any write transaction.
async fn decide(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    code: &Code,
    language: &str,
    now: i64,
) -> Result<Decided> {
    let Some(status) = look_up(pool, code).await? else {
        return Ok(Decided::Grant(None));
    };
    let batch = status.batch;
    if status.redeemed_at.is_some() || batch.disabled_at.is_some() {
        return Ok(Decided::Grant(None));
    }
    let Some((product, plan)) = products.plan(&batch.product, &batch.plan) else {
        return Ok(Decided::Grant(None));
    };
    let hooks = products.hooks();
    let exports = hooks.exports(&product.slug);
    if !exports.redeem && !exports.adjust_grant {
        return Ok(Decided::Grant(None));
    }
    let proposed = hooks::draft(
        pool,
        products,
        product,
        plan,
        user_id,
        Source::Code,
        &batch.name,
        now,
    )
    .await?;
    let mut draft = proposed.clone();
    if exports.redeem {
        let info = CodeInfo {
            batch: batch.id,
            plan: batch.plan.clone(),
            note: batch.name.clone(),
            language: language.to_owned(),
        };
        match hooks.redeem(&product.slug, &info, &proposed).await {
            Ok(Ok(redeemed)) => {
                let taken = hooks::accept(&proposed, &redeemed);
                draft.months = taken.months;
                draft.days = taken.days;
                draft.seats = taken.seats.unwrap_or(proposed.seats);
                draft.note = taken.note;
            }
            Ok(Err(refusal)) => return Ok(Decided::Refused(refusal)),
            Err(message) => return Err(hooks::plugin_error(&product.slug, "redeem", message)),
        }
    }
    let adjust = match hooks::adjust(products, &product.slug, &draft).await? {
        Some(adjust) => adjust,
        None => hooks::accept(&proposed, &draft),
    };
    Ok(Decided::Grant(Some((batch.id, adjust))))
}

/// Redeems `text`, which is no code of the engine (it does not parse as one, or no batch has
/// it), for account `user_id` through the products' plugins (`redeem-foreign`): the plugin of
/// `product` if one is given (a device's product), otherwise each plugin that exports the hook,
/// in the order of the products' slugs, until one takes it. The grant it answers is of a plan of
/// its own product, adjusted (`adjust-grant`), with `source = plugin` and the plugin's
/// reference. `None` when no plugin takes the text.
#[allow(clippy::too_many_arguments)]
pub async fn redeem_foreign(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    text: &str,
    product: Option<&str>,
    by: impl Into<Redeemer>,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Option<Redeemed>> {
    let Redeemer { actor, language } = by.into();
    let text = text.trim();
    if text.is_empty() || text.len() > 256 {
        return Ok(None);
    }
    let hooks = products.hooks();
    let candidates: Vec<&Product> = products
        .iter()
        .filter(|candidate| product.is_none_or(|slug| slug == candidate.slug))
        .filter(|candidate| hooks.exports(&candidate.slug).redeem_foreign)
        .collect();
    for candidate in candidates {
        let slug = candidate.slug.as_str();
        let answer = hooks
            .redeem_foreign(slug, text, user_id, &language)
            .await
            .map_err(|message| hooks::plugin_error(slug, "redeem-foreign", message))?;
        let draft = match answer {
            Ok(Some(draft)) => draft,
            Ok(None) => continue,
            Err(refusal) => return Ok(Some(Redeemed::Refused(refusal))),
        };
        let Some(plan) = candidate.plan(&draft.plan) else {
            return Err(Error::Plugin(format!(
                "the plugin of {slug} granted {:?}, which is no plan of the product",
                draft.plan
            )));
        };
        let reference: String = draft.reference.chars().take(64).collect();
        let proposed = hooks::draft(
            pool,
            products,
            candidate,
            plan,
            user_id,
            Source::Plugin,
            &reference,
            now,
        )
        .await?;
        let taken = hooks::accept(&proposed, &draft);
        let draft = hooks::Draft {
            months: taken.months,
            days: taken.days,
            seats: taken.seats.unwrap_or(proposed.seats),
            note: taken.note,
            ..proposed.clone()
        };
        let adjust = hooks::adjust(products, slug, &draft)
            .await?
            .unwrap_or_else(|| hooks::accept(&proposed, &draft));
        let (entitlement, grant) = entitlements::grant(
            pool,
            products,
            user_id,
            &NewGrant {
                source_ref: &reference,
                client_ip,
                adjust: Some(&adjust),
                ..NewGrant::of(candidate, plan, Source::Plugin, actor)
            },
            now,
        )
        .await?;
        return Ok(Some(Redeemed::Granted {
            batch: format!("plugin:{slug}"),
            entitlement: Box::new(entitlement),
            grant: Box::new(grant),
        }));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_twenty_characters_of_crockfords_alphabet() {
        for _ in 0..100 {
            let code = Code::generate();
            assert_eq!(code.as_str().len(), CODE_LEN);
            assert!(code.as_str().bytes().all(|b| ALPHABET.contains(&b)));
            assert_eq!(Code::parse(&code.grouped()), Some(code.clone()));
        }
    }

    #[test]
    fn typing_is_forgiving() {
        let code = Code::parse("ABCDE-FGH1J-KMNPQ-RSTVW").unwrap();
        assert_eq!(code.as_str(), "ABCDEFGH1JKMNPQRSTVW");
        assert_eq!(code.grouped(), "ABCDE-FGH1J-KMNPQ-RSTVW");
        assert_eq!(code.to_string(), "ABCDE-FGH1J-KMNPQ-RSTVW");
        for typed in [
            "abcde fghij kmnpq rstvw",
            " abcdefghljkmnpqrstvw\n",
            "ＡＢＣＤＥ－ＦＧＨＩＪ－ＫＭＮＰＱ－ＲＳＴＶＷ",
            "ABCDE\u{3000}FGHIJ-KMNPQ-RSTVW",
        ] {
            assert_eq!(Code::parse(typed).as_ref(), Some(&code), "{typed:?}");
        }
        assert_eq!(
            Code::parse("0O0O0-00000-00000-0000o").unwrap().as_str(),
            "0".repeat(20)
        );
        for wrong in [
            "",
            "ABCDE-FGHJK-MNPQR-STVW",
            "ABCDE-FGHJK-MNPQR-STVWX-Y",
            "ABCDE-FGHJK-MNPQR-STVWU",
            "ABCDE_FGHJK_MNPQR_STVWX",
            "ABCDE-FGHJK-MNPQR-STVWé",
        ] {
            assert_eq!(Code::parse(wrong), None, "{wrong:?}");
        }
        assert_eq!(format!("{code:?}"), "Code(…)");
    }

    #[test]
    fn batch_names_are_slugs() {
        for good in ["a", "2026-launch", "example-app.year_1", &"x".repeat(64)] {
            assert!(is_batch_name(good), "{good}");
        }
        for bad in ["", "-a", ".a", "A", "a b", "批次", &"x".repeat(65)] {
            assert!(!is_batch_name(bad), "{bad}");
        }
        let products = crate::products::testing();
        assert!(is_code_product(&products, "example-app"));
        assert!(!is_code_product(&products, "example-remote"));
        assert!(!is_code_product(&products, "unknown"));
    }
}
