//! What deleting an account would end, and what stops it: the account page shows both before
//! the account deletes itself, the admin UI before an admin deletes it.
//!
//! - **Blockers** ([`Blocker`]) refuse an account's own deletion until it deals with them: a bill
//!   of metered usage to be paid, which an admin sees and may still delete the account with; an
//!   organization it pays for, which refuses an admin's deletion too (D19).
//! - **Endings** ([`Ending`]) are what goes with the account, for it to know: the time it paid
//!   for, the offer prices it kept, codes it bought that nobody redeemed (they stay valid), its
//!   auto-renewals (cancelled, at their channels too, [`crate::mandates`]), prepaid credits left
//!   (forfeited, D19), metered usage not billed yet, and the records of its sales, which stay
//!   anonymized for the books.

use crate::{
    bills, codes, credits, db::Pool, entitlements, error::Result, mandates::State,
    products::Products,
};

/// What refuses an account's own deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Blocker {
    /// A bill of metered usage is to be paid ([`crate::bills`]).
    UnpaidBill {
        /// Its number.
        number: String,
        /// What it comes to, in minor units.
        amount: i64,
        /// Its currency.
        currency: String,
    },
    /// The account pays for an organization ([`crate::organizations`]): it hands the
    /// organization to another payer, or dissolves it, first (D19). An admin's deletion is
    /// refused too.
    PaysForOrganization {
        /// The organization's name.
        name: String,
    },
}

impl Blocker {
    /// The code APIs answer with.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UnpaidBill { .. } => "unpaid_bill",
            Self::PaysForOrganization { .. } => "pays_for_organization",
        }
    }
}

/// What goes with an account.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Ending {
    /// Time of a product left: it ends with the account, unrefunded.
    Subscription {
        /// The product.
        product: String,
        /// Until when it was paid.
        paid_until: i64,
    },
    /// Offer prices the account kept for plans of a product: they are lost.
    KeptPrices {
        /// The product.
        product: String,
        /// How many plans.
        count: i64,
    },
    /// Codes the account bought to give that nobody redeemed: they stay valid, for whoever
    /// has them.
    UnredeemedCodes {
        /// The product.
        product: String,
        /// How many.
        count: i64,
    },
    /// An auto-renewal of a product: it is cancelled, at its channel too.
    AutoRenewal {
        /// The product.
        product: String,
        /// The payment channel.
        channel: String,
    },
    /// The automatic payment of its postpaid bills of a metered product (a mandate of bills,
    /// D42): cancelled, at its channel too.
    AutomaticBills {
        /// The metered product.
        product: String,
        /// The payment channel.
        channel: String,
    },
    /// Prepaid credits of a product left: forfeited (D19), not refunded.
    Credits {
        /// The product whose usage they would have paid.
        product: String,
        /// How much, in minor units.
        balance: i64,
        /// Its currency.
        currency: String,
    },
    /// Metered usage of a product this month on a postpaid account: not billed.
    UnbilledUsage {
        /// The product whose usage it is.
        product: String,
        /// What it came to, in minor units.
        amount: i64,
        /// Its currency.
        currency: String,
    },
    /// Its orders: kept for the books without the account for this many years, then deleted.
    Records {
        /// How many.
        orders: i64,
        /// For how many years.
        years: u32,
    },
}

impl Ending {
    /// The code APIs answer with.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Subscription { .. } => "subscription",
            Self::KeptPrices { .. } => "kept_prices",
            Self::UnredeemedCodes { .. } => "unredeemed_codes",
            Self::AutoRenewal { .. } => "auto_renewal",
            Self::AutomaticBills { .. } => "automatic_bills",
            Self::Credits { .. } => "credits",
            Self::UnbilledUsage { .. } => "unbilled_usage",
            Self::Records { .. } => "records",
        }
    }
}

/// What deleting an account would end, and what stops it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Review {
    /// What refuses its own deletion.
    pub blockers: Vec<Blocker>,
    /// What goes with it.
    pub endings: Vec<Ending>,
}

/// What deleting account `user_id` at `now` would end, and what stops it; the records of
/// sales are kept `retention_years` (`[billing]`).
pub async fn review(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    retention_years: u32,
    now: i64,
) -> Result<Review> {
    let mut endings = Vec::new();
    for entitlement in entitlements::list(pool, products, user_id, now).await? {
        if entitlement.paid_until > now {
            endings.push(Ending::Subscription {
                product: entitlement.product,
                paid_until: entitlement.paid_until,
            });
        }
    }
    let kept: Vec<(String, i64)> = sqlx::query_as(
        "SELECT product, COUNT(*) FROM price_locks WHERE user_id = ? GROUP BY product \
         ORDER BY product",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    endings.extend(
        kept.into_iter()
            .map(|(product, count)| Ending::KeptPrices { product, count }),
    );
    endings.extend(
        codes::unredeemed_gifts(pool, user_id)
            .await?
            .into_iter()
            .map(|(product, count)| Ending::UnredeemedCodes { product, count }),
    );
    endings.extend(
        crate::mandates::of_user(pool, user_id)
            .await?
            .into_iter()
            .filter(|mandate| matches!(mandate.state, State::Active | State::AwaitingConsent))
            .map(|mandate| match mandate.pays {
                crate::mandates::Pays::Plan => Ending::AutoRenewal {
                    product: mandate.product,
                    channel: mandate.channel,
                },
                crate::mandates::Pays::Bills => Ending::AutomaticBills {
                    product: mandate.product,
                    channel: mandate.channel,
                },
            }),
    );
    for account in credits::forfeitable(pool, user_id).await? {
        endings.push(Ending::Credits {
            product: account.product,
            balance: account.balance,
            currency: account.currency,
        });
    }
    for bill in bills::unbilled(pool, user_id).await? {
        endings.push(Ending::UnbilledUsage {
            product: bill.product,
            amount: bill.amount,
            currency: bill.currency,
        });
    }
    let blockers = blockers(pool, user_id).await?;
    let orders: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE user_id = ? AND status <> 'pending'")
            .bind(user_id)
            .fetch_one(pool)
            .await?;
    if orders > 0 {
        endings.push(Ending::Records {
            orders,
            years: retention_years,
        });
    }
    Ok(Review { blockers, endings })
}

/// What refuses the deletion of account `user_id` now ([`Blocker`]): its unpaid bills, oldest
/// first, and the organization it pays for. The janitor postpones a deletion that is due while
/// there is one (D19).
pub async fn blockers(pool: &Pool, user_id: i64) -> Result<Vec<Blocker>> {
    let mut blockers: Vec<Blocker> = bills::unpaid(pool, user_id)
        .await?
        .into_iter()
        .map(|bill| Blocker::UnpaidBill {
            number: bill.number,
            amount: bill.amount,
            currency: bill.currency,
        })
        .collect();
    if let Some(organization) = crate::organizations::paid_by(pool, user_id).await? {
        blockers.push(Blocker::PaysForOrganization {
            name: organization.name,
        });
    }
    Ok(blockers)
}
