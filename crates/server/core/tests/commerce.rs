//! Commerce against a real database (SQLite, or MySQL with `GONO_TEST_MYSQL_URL`): upgrades
//! and downgrades on the time line, free trials, add-on seats, coupons, codes bought to give,
//! refunds, what deleting an account ends, and properties over random histories.

use std::sync::LazyLock;

use gono_server_core::{
    Username,
    audit::{self, Actor},
    codes::{self, Code},
    coupons::{self, Off, Terms},
    db::{self, Pool},
    deletion::{self, Ending},
    entitlements::{self, Entitlement, NewGrant, Source, add_months},
    orders::{self, Fulfilment, Kind, NewOrder, Order, Status},
    products::Products,
    quotes::{self, Ask, Basis, Quote, Refusal},
    refunds::{self, Effect, NewRefund},
    sales, trials,
    users::{self, NewUser},
};
use rand::{RngExt as _, SeedableRng as _, rngs::StdRng};

const DAY: i64 = 86_400;
/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;
const PRODUCT: &str = "example-tiered";

/// A product of two tiers on sale in CNY (and a little in USD), with an offer on the pro year
/// for 30 days from `NOW`, add-on seats, trials and coupons.
static REGISTRY: LazyLock<Products> = LazyLock::new(|| {
    Products::from_toml(
        r#"
[products.example-tiered]
name = "Example Tiered"
class = "licence-only"
seats = 2

[products.example-tiered.tiers.basic]
rank = 1

[products.example-tiered.tiers.pro]
rank = 2
seats = 4

[products.example-tiered.plans.basic-month]
tier = "basic"
months = 1

[products.example-tiered.plans.basic-year]
tier = "basic"
months = 12

[products.example-tiered.plans.pro-month]
tier = "pro"
months = 1

[products.example-tiered.plans.pro-year]
tier = "pro"
months = 12

[products.example-tiered.plans.trial]
tier = "pro"
days = 7
trial = true

[products.example-tiered.plans.trial-mandate]
tier = "pro"
days = 14
trial = true
trial_mandate = true
converts_to = "pro-month"

[products.example-tiered.sale.prices.CNY]
basic-month = "10"
basic-year = "100"
pro-month = "30"
pro-year = "300"

[products.example-tiered.sale.prices.USD]
pro-month = "5"

[products.example-tiered.sale.seat_prices.CNY]
basic = "3"
pro = "6"

[products.example-tiered.sale.offer]
starts = 2026-12-05T00:00:00Z
ends = 2027-01-04T00:00:00Z

[products.example-tiered.sale.offer.prices.CNY]
pro-year = "240"

[products.example-tiered.coupons.spring]
percent_off = 20

[products.example-tiered.coupons.five-off]
amount_off = "5"
currencies = ["CNY"]
plans = ["pro-month"]
uses = 2
per_account = 1
"#,
    )
    .unwrap()
});

async fn fixture() -> (tempfile::TempDir, Pool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    (dir, pool)
}

async fn user(pool: &Pool, name: &str) -> i64 {
    let username = Username::new(name).unwrap();
    users::create(
        pool,
        &NewUser {
            username: &username,
            display_name: name,
            password_hash: "x",
            is_admin: false,
            services: gono_server_core::services::Services::ALL,
        },
        |_| Ok(()),
    )
    .await
    .unwrap()
}

fn ask<'a>(kind: Kind, plan: &'a str, quantity: i64, coupon: Option<&'a str>) -> Ask<'a> {
    Ask {
        product: PRODUCT,
        kind,
        plan,
        quantity,
        currency: "CNY",
        coupon,
    }
}

async fn quote(
    pool: &Pool,
    user_id: Option<i64>,
    ask: &Ask<'_>,
    at: i64,
) -> Result<Quote, Refusal> {
    quotes::quote(pool, &REGISTRY, user_id, ask, at)
        .await
        .unwrap()
}

/// Places an order of `ask` for `user_id` at `at`.
async fn place(pool: &Pool, user_id: i64, ask: &Ask<'_>, at: i64) -> Result<Order, Refusal> {
    orders::create(
        pool,
        &REGISTRY,
        &NewOrder {
            user_id,
            product: ask.product,
            kind: ask.kind,
            plan: ask.plan,
            quantity: ask.quantity,
            currency: ask.currency,
            coupon: ask.coupon,
            channel: "example-pay",
        },
        at,
    )
    .await
    .unwrap()
}

/// Pays order `order` at `at`: the order afterwards and the entitlement.
async fn pay(pool: &Pool, order: &Order, at: i64) -> (Order, Option<Entitlement>) {
    let channel_ref = format!("T-{}", order.id);
    match orders::fulfil(pool, &REGISTRY, order.id, &channel_ref, None, at)
        .await
        .unwrap()
    {
        Fulfilment::Paid {
            order, entitlement, ..
        } => (order, entitlement.map(|entitlement| *entitlement)),
        other => panic!("order {} not paid: {other:?}", order.id),
    }
}

/// Buys `ask` for `user_id` at `at`, paid at once.
async fn buy(pool: &Pool, user_id: i64, ask: &Ask<'_>, at: i64) -> (Order, Option<Entitlement>) {
    let order = place(pool, user_id, ask, at).await.unwrap();
    pay(pool, &order, at).await
}

async fn refund(
    pool: &Pool,
    order_id: i64,
    amount: i64,
    effect: Effect,
    at: i64,
) -> Result<refunds::Refund, refunds::Refusal> {
    refunds::refund(
        pool,
        &REGISTRY,
        &NewRefund {
            order_id,
            amount,
            effect,
            reason: "test",
            actor: Actor::Admin,
            origin: refunds::Origin::Admin,
            admin: Some("root"),
            channel_ref: None,
            client_ip: None,
        },
        at,
    )
    .await
    .unwrap()
}

async fn current(pool: &Pool, user_id: i64, at: i64) -> Entitlement {
    entitlements::get(pool, &REGISTRY, user_id, PRODUCT, at)
        .await
        .unwrap()
        .unwrap()
}

/// The time line: tier, plan, start and end of each period.
async fn line(pool: &Pool, user_id: i64) -> Vec<(String, String, i64, i64)> {
    entitlements::periods(pool, user_id, PRODUCT)
        .await
        .unwrap()
        .into_iter()
        .map(|period| (period.tier, period.plan, period.starts_at, period.ends_at))
        .collect()
}

fn period(tier: &str, plan: &str, starts: i64, ends: i64) -> (String, String, i64, i64) {
    (tier.to_owned(), plan.to_owned(), starts, ends)
}

fn ceil(a: i64, b: i64) -> i64 {
    (a + b - 1) / b
}

async fn coupon_uses(pool: &Pool, order_id: i64) -> Vec<String> {
    sqlx::query_scalar("SELECT status FROM coupon_uses WHERE order_id = ?")
        .bind(order_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn upgrades_pay_with_the_time_left_and_refunds_undo_them() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let (basic, _) = buy(&pool, alice, &ask(Kind::Plan, "basic-month", 1, None), NOW).await;
    let month = add_months(NOW, 1) - NOW;
    let before = line(&pool, alice).await;
    assert_eq!(before, [period("basic", "basic-month", NOW, NOW + month)]);

    // Nothing to upgrade to a tier the account does not exceed, nor without an account.
    assert_eq!(
        quote(
            &pool,
            Some(alice),
            &ask(Kind::Upgrade, "basic-year", 1, None),
            NOW
        )
        .await,
        Err(Refusal::NothingToUpgrade)
    );
    assert_eq!(
        quote(&pool, None, &ask(Kind::Upgrade, "pro-month", 1, None), NOW).await,
        Err(Refusal::SignIn)
    );

    // Ten days in, two thirds of the month are left: credit for what they were paid.
    let at = NOW + 10 * DAY;
    let left = month - 10 * DAY;
    let upgrade = quote(
        &pool,
        Some(alice),
        &ask(Kind::Upgrade, "pro-month", 1, None),
        at,
    )
    .await
    .unwrap();
    let credit = 1000 * left / month;
    assert_eq!((upgrade.price, upgrade.credit), (3000, credit));
    assert_eq!(upgrade.amount, 3000 - credit);
    let pro_month = add_months(at, 1) - at;
    assert_eq!(upgrade.secs, Some(pro_month));
    assert_eq!(upgrade.until, Some(at + pro_month));
    assert_eq!(upgrade.replaces.as_deref(), Some("basic"));

    let order = place(&pool, alice, &ask(Kind::Upgrade, "pro-month", 1, None), at)
        .await
        .unwrap();
    assert_eq!(
        (order.kind, order.amount, order.credit),
        (Kind::Upgrade, upgrade.amount, credit)
    );
    // Paid an hour later: the credit is worked out again, a little less.
    let (paid, entitlement) = pay(&pool, &order, at + 3600).await;
    let credit_paid = 1000 * (left - 3600) / month;
    assert_eq!(paid.credit, credit_paid);
    let entitlement = entitlement.unwrap();
    assert_eq!((entitlement.tier.as_str(), entitlement.seats), ("pro", 4));
    let secs = pro_month * (upgrade.amount + credit_paid) / 3000;
    assert_eq!(
        line(&pool, alice).await,
        [
            period("basic", "basic-month", NOW, at + 3600),
            period("pro", "pro-month", at + 3600, at + 3600 + secs)
        ]
    );
    assert_eq!(entitlement.paid_until, at + 3600 + secs);
    assert_eq!(entitlement.next_tier, None);

    // The basic order cannot be refunded while the upgrade took its time over: not in full,
    // and not by keeping or shrinking its time either, which would pay its value out again.
    for effect in [Effect::Full, Effect::Keep, Effect::Shrink] {
        assert_eq!(
            refund(&pool, basic.id, basic.amount, effect, at + 7200).await,
            Err(refunds::Refusal::UpgradeFirst(order.id)),
            "{effect:?}"
        );
    }
    // Refunding the upgrade puts the account back where it was.
    let refunded = refund(&pool, order.id, paid.amount, Effect::Full, at + 7200)
        .await
        .unwrap();
    assert_eq!(refunded.secs, secs);
    assert_eq!(line(&pool, alice).await, before);
    let after = current(&pool, alice, at + 7200).await;
    assert_eq!(
        (after.tier.as_str(), after.paid_until),
        ("basic", NOW + month)
    );
    assert_eq!(
        orders::get(&pool, order.id).await.unwrap().unwrap().status,
        Status::Refunded
    );
    // Then the basic order may go too.
    refund(&pool, basic.id, basic.amount, Effect::Full, at + 7200)
        .await
        .unwrap();
    assert!(line(&pool, alice).await.is_empty());
}

#[tokio::test]
async fn higher_tiers_run_first_and_lower_ones_wait() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let (_, _) = buy(&pool, alice, &ask(Kind::Plan, "pro-month", 1, None), NOW).await;
    let pro_end = add_months(NOW, 1);
    // A downgrade: basic waits for the end of pro.
    let (_, after) = buy(
        &pool,
        alice,
        &ask(Kind::Plan, "basic-month", 1, None),
        NOW + DAY,
    )
    .await;
    let after = after.unwrap();
    assert_eq!(after.tier, "pro");
    assert_eq!(after.tier_until, pro_end);
    assert_eq!(after.next_tier.as_deref(), Some("basic"));
    let basic_end = add_months(pro_end, 1);
    assert_eq!(after.paid_until, basic_end);
    assert_eq!(
        line(&pool, alice).await,
        [
            period("pro", "pro-month", NOW, pro_end),
            period("basic", "basic-month", pro_end, basic_end)
        ]
    );
    let later = current(&pool, alice, pro_end + DAY).await;
    assert_eq!((later.tier.as_str(), later.seats), ("basic", 2));

    // A higher tier bought as a plan, not an upgrade, interrupts the lower one, which goes on
    // after it.
    let bob = user(&pool, "bob").await;
    buy(&pool, bob, &ask(Kind::Plan, "basic-month", 1, None), NOW).await;
    let at = NOW + 10 * DAY;
    buy(&pool, bob, &ask(Kind::Plan, "pro-month", 1, None), at).await;
    let pro = add_months(at, 1) - at;
    let basic = add_months(NOW, 1) - NOW;
    assert_eq!(
        line(&pool, bob).await,
        [
            period("basic", "basic-month", NOW, at),
            period("pro", "pro-month", at, at + pro),
            period(
                "basic",
                "basic-month",
                at + pro,
                at + pro + basic - 10 * DAY
            )
        ]
    );
}

#[tokio::test]
async fn trials_are_given_once_per_account_and_product() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let offered: Vec<&str> = trials::offered(REGISTRY.find(PRODUCT).unwrap())
        .map(|plan| plan.id.as_str())
        .collect();
    assert_eq!(
        offered,
        ["trial"],
        "a trial with a mandate starts when the mandate is signed"
    );
    let with_mandate: Vec<(&str, &str)> =
        trials::offered_with_mandate(REGISTRY.find(PRODUCT).unwrap())
            .map(|(trial, converts_to)| (trial.id.as_str(), converts_to.id.as_str()))
            .collect();
    assert_eq!(with_mandate, [("trial-mandate", "pro-month")]);
    assert!(
        !REGISTRY
            .warnings()
            .iter()
            .any(|warning| warning.contains("trial-mandate"))
    );
    for plan in ["trial-mandate", "pro-month", "nothing"] {
        assert_eq!(
            trials::start(
                &pool,
                &REGISTRY,
                alice,
                PRODUCT,
                plan,
                Actor::User,
                gono_server_core::hooks::Client::Browser,
                None,
                NOW
            )
            .await
            .unwrap(),
            Err(trials::Refusal::NoTrial),
            "{plan}"
        );
    }
    let started = trials::start(
        &pool,
        &REGISTRY,
        alice,
        PRODUCT,
        "trial",
        Actor::User,
        gono_server_core::hooks::Client::Browser,
        None,
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(started.trial);
    assert_eq!(
        (started.tier.as_str(), started.paid_until),
        ("pro", NOW + 7 * DAY)
    );
    assert_eq!(
        trials::used(&pool, alice, PRODUCT).await.unwrap(),
        Some(("trial".to_owned(), NOW))
    );
    assert_eq!(
        trials::start(
            &pool,
            &REGISTRY,
            alice,
            PRODUCT,
            "trial",
            Actor::User,
            gono_server_core::hooks::Client::Browser,
            None,
            NOW + DAY
        )
        .await
        .unwrap(),
        Err(trials::Refusal::Used)
    );
    // Trials cost nothing and are not sold.
    assert_eq!(
        quote(&pool, Some(alice), &ask(Kind::Plan, "trial", 1, None), NOW).await,
        Err(Refusal::NotSold)
    );
    // The reminder before the end tells of a trial.
    let due = sales::due_reminders(&pool, &REGISTRY, &[PRODUCT], NOW + 3 * DAY, 10)
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert!(due[0].trial);
    // Bought after the trial started, the plan follows it.
    let (_, after) = buy(
        &pool,
        alice,
        &ask(Kind::Plan, "pro-month", 1, None),
        NOW + DAY,
    )
    .await;
    let after = after.unwrap();
    assert!(after.trial);
    assert_eq!(after.paid_until, add_months(NOW + 7 * DAY, 1));
    let due = sales::due_reminders(&pool, &REGISTRY, &[PRODUCT], after.paid_until - DAY, 10)
        .await
        .unwrap();
    assert!(!due[0].trial);
}

#[tokio::test]
async fn add_on_seats_run_until_the_tier_ends() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    assert_eq!(
        quote(&pool, Some(alice), &ask(Kind::Seats, "", 1, None), NOW).await,
        Err(Refusal::NoSeats)
    );
    buy(&pool, alice, &ask(Kind::Plan, "pro-month", 1, None), NOW).await;
    let end = add_months(NOW, 1);
    let days = ceil(end - NOW, DAY);
    let two = quote(&pool, Some(alice), &ask(Kind::Seats, "", 2, None), NOW)
        .await
        .unwrap();
    assert_eq!(two.until, Some(end));
    assert_eq!(two.amount, ceil(600 * 2 * days, 30));
    assert_eq!(two.plan, "pro-month");
    let (first, after) = buy(&pool, alice, &ask(Kind::Seats, "", 2, None), NOW).await;
    let after = after.unwrap();
    assert_eq!(
        (after.base_seats, after.extra_seats, after.seats),
        (4, 2, 6)
    );
    assert_eq!(after.extra_seats_until, Some(end));
    assert_eq!(first.replaces.as_deref(), Some("0@0"));

    // One more ten days later: the new seat for the days left.
    let at = NOW + 10 * DAY;
    let (second, after) = buy(&pool, alice, &ask(Kind::Seats, "", 1, None), at).await;
    assert_eq!(second.amount, ceil(600 * ceil(end - at, DAY), 30));
    assert_eq!(after.unwrap().seats, 7);
    // At most 50 seats in all; no coupons; not in a currency without seat prices.
    assert_eq!(
        quote(&pool, Some(alice), &ask(Kind::Seats, "", 44, None), at).await,
        Err(Refusal::Quantity)
    );
    assert_eq!(
        quote(
            &pool,
            Some(alice),
            &ask(Kind::Seats, "", 1, Some("spring")),
            at
        )
        .await,
        Err(Refusal::Coupon(coupons::Refusal::NotForKind))
    );
    assert_eq!(
        quote(
            &pool,
            Some(alice),
            &Ask {
                currency: "USD",
                ..ask(Kind::Seats, "", 1, None)
            },
            at
        )
        .await,
        Err(Refusal::NoSeats)
    );
    // Seats cannot shrink; refunding the first order takes its two seats off; the latest
    // puts the seats back as they were before it.
    assert_eq!(
        refund(&pool, first.id, 100, Effect::Shrink, at).await,
        Err(refunds::Refusal::CannotShrink)
    );
    refund(&pool, first.id, first.amount, Effect::Full, at)
        .await
        .unwrap();
    assert_eq!(current(&pool, alice, at).await.extra_seats, 1);
    refund(&pool, second.id, second.amount, Effect::Full, at)
        .await
        .unwrap();
    let back = current(&pool, alice, at).await;
    assert_eq!((back.extra_seats, back.seats), (0, 4));
    // They end with their end.
    let (_, _) = buy(&pool, alice, &ask(Kind::Seats, "", 3, None), at).await;
    assert_eq!(current(&pool, alice, end - 1).await.seats, 7);
    assert_eq!(current(&pool, alice, end).await.extra_seats, 0);
}

#[tokio::test]
async fn coupons_give_the_lowest_price_and_are_used_up() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let carol = user(&pool, "carol").await;

    // 20% off, typed any way.
    let spring = quote(
        &pool,
        Some(alice),
        &ask(Kind::Plan, "pro-month", 1, Some(" Spr-ing ")),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        (spring.basis, spring.price, spring.amount),
        (Basis::Coupon, 2400, 2400)
    );
    assert_eq!(spring.coupon.as_deref(), Some("SPRING"));
    // Never combined: the offer of the pro year is as low, and wins.
    let year = quote(
        &pool,
        Some(alice),
        &ask(Kind::Plan, "pro-year", 1, Some("spring")),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        (year.basis, year.price, year.coupon_price),
        (Basis::Offer, 24_000, Some(24_000))
    );
    let order = place(
        &pool,
        alice,
        &ask(Kind::Plan, "pro-year", 1, Some("spring")),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(order.coupon, None);
    assert!(coupon_uses(&pool, order.id).await.is_empty());
    assert_eq!(
        quote(
            &pool,
            Some(alice),
            &ask(Kind::Plan, "pro-month", 1, Some("autumn")),
            NOW
        )
        .await,
        Err(Refusal::Coupon(coupons::Refusal::Unknown))
    );

    // Five off the pro month, twice in all and once per account. A pending order holds its
    // use; closing it releases it; paying it takes it.
    let five = |coupon| ask(Kind::Plan, "pro-month", 1, coupon);
    let held = place(&pool, alice, &five(Some("five-off")), NOW)
        .await
        .unwrap();
    assert_eq!(
        (held.amount, held.coupon.as_deref()),
        (2500, Some("FIVEOFF"))
    );
    assert_eq!(coupon_uses(&pool, held.id).await, ["held"]);
    assert_eq!(
        place(&pool, alice, &five(Some("five-off")), NOW).await,
        Err(Refusal::Coupon(coupons::Refusal::UsedByAccount))
    );
    assert!(orders::close(&pool, held.id, NOW).await.unwrap());
    assert!(coupon_uses(&pool, held.id).await.is_empty());
    // A payment reported after the closing opens the order again: it holds its use again.
    assert!(orders::reopen(&pool, held.id, NOW).await.unwrap());
    assert_eq!(coupon_uses(&pool, held.id).await, ["held"]);
    assert_eq!(
        place(&pool, alice, &five(Some("five-off")), NOW).await,
        Err(Refusal::Coupon(coupons::Refusal::UsedByAccount))
    );
    assert!(orders::close(&pool, held.id, NOW).await.unwrap());
    let (paid, _) = buy(&pool, alice, &five(Some("five-off")), NOW).await;
    assert_eq!(coupon_uses(&pool, paid.id).await, ["used"]);
    buy(&pool, bob, &five(Some("five-off")), NOW).await;
    assert_eq!(
        place(&pool, carol, &five(Some("five-off")), NOW).await,
        Err(Refusal::Coupon(coupons::Refusal::UsedUp))
    );
    assert_eq!(
        quote(
            &pool,
            Some(carol),
            &ask(Kind::Plan, "pro-year", 1, Some("five-off")),
            NOW
        )
        .await,
        Err(Refusal::Coupon(coupons::Refusal::NotForPlan))
    );
    // A refund keeps the use.
    refund(&pool, paid.id, paid.amount, Effect::Full, NOW)
        .await
        .unwrap();
    assert_eq!(coupon_uses(&pool, paid.id).await, ["used"]);
    assert_eq!(
        coupons::uses_of(&pool, PRODUCT, "five-off").await.unwrap(),
        2
    );

    // Coupons made in bulk: half off, for one currency, until disabled.
    let made = coupons::create(
        &pool,
        &REGISTRY,
        &coupons::NewBatch {
            product: PRODUCT,
            batch: "launch",
            count: 3,
            terms: Terms {
                off: Off::Percent(50),
                plans: Vec::new(),
                currencies: vec!["CNY".to_owned()],
                uses: None,
                per_account: Some(1),
                starts: None,
                ends: Some(NOW + 30 * DAY),
            },
            actor: Actor::Cli,
        },
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(made.len(), 3);
    assert!(made.iter().all(|code| code.len() == coupons::CODE_LEN));
    let typed = coupons::grouped(&made[0]).to_lowercase();
    let half = quote(
        &pool,
        Some(carol),
        &ask(Kind::Plan, "basic-month", 1, Some(&typed)),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!((half.basis, half.amount), (Basis::Coupon, 500));
    assert_eq!(
        quote(
            &pool,
            Some(carol),
            &ask(Kind::Plan, "basic-month", 1, Some(&typed)),
            NOW + 30 * DAY
        )
        .await,
        Err(Refusal::Coupon(coupons::Refusal::Ended))
    );
    assert!(
        coupons::set_disabled(&pool, "launch", true, NOW)
            .await
            .unwrap()
    );
    assert_eq!(
        quote(
            &pool,
            Some(carol),
            &ask(Kind::Plan, "basic-month", 1, Some(&typed)),
            NOW
        )
        .await,
        Err(Refusal::Coupon(coupons::Refusal::Disabled))
    );
    let batches = coupons::batches(&pool).await.unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!((batches[0].name.as_str(), batches[0].size), ("launch", 3));
    assert!(batches[0].disabled_at.is_some());
    assert!(
        coupons::create(
            &pool,
            &REGISTRY,
            &coupons::NewBatch {
                product: PRODUCT,
                batch: "launch",
                count: 1,
                terms: batches[0].terms.clone(),
                actor: Actor::Cli,
            },
            NOW,
        )
        .await
        .is_err(),
        "a batch of this name exists"
    );

    // The purchase page's quotes leave a coupon that does not apply out, and say why.
    let (plans, refused) = quotes::plans(
        &pool,
        &REGISTRY,
        PRODUCT,
        "CNY",
        Some(carol),
        Some("five-off"),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(refused, Some(coupons::Refusal::NotForPlan));
    let prices: Vec<(&str, i64)> = plans
        .iter()
        .map(|quote| (quote.plan.as_str(), quote.amount))
        .collect();
    assert_eq!(
        prices,
        [
            ("basic-month", 1000),
            ("basic-year", 10_000),
            ("pro-month", 3000),
            ("pro-year", 24_000)
        ]
    );
}

#[tokio::test]
async fn codes_bought_to_give_are_the_buyers_until_redeemed() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let carol = user(&pool, "carol").await;
    assert_eq!(
        quote(
            &pool,
            Some(alice),
            &ask(Kind::Codes, "pro-month", 101, None),
            NOW
        )
        .await,
        Err(Refusal::Quantity)
    );
    // Codes take the coupon and the offer, never a kept price.
    let codes_quote = quote(
        &pool,
        None,
        &ask(Kind::Codes, "pro-month", 3, Some("spring")),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!((codes_quote.price, codes_quote.amount), (2400, 7200));
    let (order, entitlement) = buy(
        &pool,
        alice,
        &ask(Kind::Codes, "pro-month", 3, Some("spring")),
        NOW,
    )
    .await;
    assert_eq!(entitlement, None, "buying codes grants the buyer nothing");
    assert!(!order.offer);
    let (gifts, disabled) = codes::of_order(&pool, order.id).await.unwrap();
    assert_eq!(gifts.len(), 3);
    assert!(!disabled);
    assert!(gifts.iter().all(|gift| gift.redeemed_at.is_none()));

    let code = Code::parse(&gifts[0].code).unwrap();
    let redeemed = codes::redeem(&pool, &REGISTRY, bob, &code, Actor::User, None, NOW + DAY)
        .await
        .unwrap();
    assert!(
        matches!(redeemed, codes::Redeemed::Granted { .. }),
        "{redeemed:?}"
    );
    assert_eq!(current(&pool, bob, NOW + DAY).await.tier, "pro");
    let (gifts, _) = codes::of_order(&pool, order.id).await.unwrap();
    assert_eq!(
        gifts
            .iter()
            .filter(|gift| gift.redeemed_at.is_some())
            .count(),
        1
    );

    // The review before deleting the account counts the codes nobody redeemed.
    let review = deletion::review(&pool, &REGISTRY, alice, 10, NOW + DAY)
        .await
        .unwrap();
    assert!(review.blockers.is_empty());
    assert!(review.endings.contains(&Ending::UnredeemedCodes {
        product: PRODUCT.to_owned(),
        count: 2
    }));
    assert!(review.endings.contains(&Ending::Records {
        orders: 1,
        years: 10
    }));

    // A full refund disables the codes nobody redeemed; the redeemed one stays.
    refund(&pool, order.id, order.amount, Effect::Full, NOW + 2 * DAY)
        .await
        .unwrap();
    let (_, disabled) = codes::of_order(&pool, order.id).await.unwrap();
    assert!(disabled);
    let code = Code::parse(&gifts[1].code).unwrap();
    let refused = codes::redeem(
        &pool,
        &REGISTRY,
        carol,
        &code,
        Actor::User,
        None,
        NOW + 3 * DAY,
    )
    .await
    .unwrap();
    assert!(
        !matches!(refused, codes::Redeemed::Granted { .. }),
        "{refused:?}"
    );
    assert_eq!(current(&pool, bob, NOW + 3 * DAY).await.tier, "pro");
}

#[tokio::test]
async fn refunds_take_back_all_part_or_nothing() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let (year, _) = buy(&pool, alice, &ask(Kind::Plan, "basic-year", 1, None), NOW).await;
    let secs = add_months(NOW, 12) - NOW;
    assert_eq!(
        refund(&pool, year.id, 10_001, Effect::Keep, NOW).await,
        Err(refunds::Refusal::Amount)
    );
    assert_eq!(
        refund(&pool, year.id, 0, Effect::Keep, NOW).await,
        Err(refunds::Refusal::Amount)
    );
    // Money back, time kept.
    let kept = refund(&pool, year.id, 1000, Effect::Keep, NOW)
        .await
        .unwrap();
    assert_eq!(kept.secs, 0);
    assert_eq!(current(&pool, alice, NOW).await.paid_until, NOW + secs);
    // Half of the rest back, half the time gone: what was paid in all counts.
    let shrunk = refund(&pool, year.id, 4000, Effect::Shrink, NOW + DAY)
        .await
        .unwrap();
    let left = secs * (10_000 - 5000) / 10_000;
    assert_eq!(shrunk.secs, secs - left);
    assert_eq!(
        current(&pool, alice, NOW + DAY).await.paid_until,
        NOW + left
    );
    // Only what is left of the payment can be given back.
    assert_eq!(
        refund(&pool, year.id, 5001, Effect::Full, NOW + DAY).await,
        Err(refunds::Refusal::Amount)
    );
    let full = refund(&pool, year.id, 5000, Effect::Full, NOW + DAY)
        .await
        .unwrap();
    assert_eq!(full.secs, left);
    assert!(line(&pool, alice).await.is_empty());
    let all: Vec<(i64, Effect)> = refunds::of_order(&pool, year.id)
        .await
        .unwrap()
        .iter()
        .map(|refund| (refund.amount, refund.effect))
        .collect();
    assert_eq!(
        all,
        [
            (1000, Effect::Keep),
            (4000, Effect::Shrink),
            (5000, Effect::Full)
        ]
    );
    // An offer price kept goes with a full refund of the order that kept it.
    let (offer, _) = buy(&pool, alice, &ask(Kind::Plan, "pro-year", 1, None), NOW).await;
    assert!(offer.offer);
    assert_eq!(sales::locks(&pool, alice, PRODUCT).await.unwrap().len(), 1);
    refund(&pool, offer.id, offer.amount, Effect::Full, NOW)
        .await
        .unwrap();
    assert!(
        sales::locks(&pool, alice, PRODUCT)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn refunds_are_audited_with_the_admin_even_after_the_account_is_deleted() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let (month, _) = buy(&pool, alice, &ask(Kind::Plan, "basic-month", 1, None), NOW).await;
    let (year, _) = buy(&pool, alice, &ask(Kind::Plan, "basic-year", 1, None), NOW).await;
    refund(&pool, month.id, 100, Effect::Keep, NOW)
        .await
        .unwrap();
    users::delete(&pool, &Username::new("alice").unwrap(), Actor::Admin, None)
        .await
        .unwrap();
    refund(&pool, year.id, 100, Effect::Keep, NOW)
        .await
        .unwrap();
    let refunded: Vec<(Option<i64>, serde_json::Value)> = audit::list(&pool, None, None, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.kind == "order.refunded")
        .map(|entry| (entry.user_id, serde_json::from_str(&entry.details).unwrap()))
        .collect();
    assert_eq!(refunded.len(), 2, "{refunded:?}");
    // Newest first: the anonymized order's refund belongs to no account.
    assert_eq!(refunded[0].0, None);
    assert_eq!(refunded[0].1["order"], year.id);
    assert_eq!(refunded[1].0, Some(alice));
    assert_eq!(refunded[1].1["order"], month.id);
    for (_, details) in &refunded {
        assert_eq!(details["admin"], "root");
    }
}

#[tokio::test]
async fn deleting_an_account_lists_what_ends() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    assert_eq!(
        deletion::review(&pool, &REGISTRY, alice, 10, NOW)
            .await
            .unwrap(),
        deletion::Review::default()
    );
    buy(&pool, alice, &ask(Kind::Plan, "pro-year", 1, None), NOW).await;
    let review = deletion::review(&pool, &REGISTRY, alice, 7, NOW + DAY)
        .await
        .unwrap();
    assert_eq!(
        review.endings,
        [
            Ending::Subscription {
                product: PRODUCT.to_owned(),
                paid_until: add_months(NOW, 12)
            },
            Ending::KeptPrices {
                product: PRODUCT.to_owned(),
                count: 1
            },
            Ending::Records {
                orders: 1,
                years: 7
            },
        ]
    );
}

/// What account `user_id` paid in all: its orders less their refunds.
async fn money_paid(pool: &Pool, user_id: i64) -> i64 {
    let paid: Vec<i64> = sqlx::query_scalar(
        "SELECT amount FROM orders WHERE user_id = ? AND status IN ('paid', 'refunded')",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .unwrap();
    let refunded: Vec<i64> = sqlx::query_scalar("SELECT amount FROM refunds WHERE user_id = ?")
        .bind(user_id)
        .fetch_all(pool)
        .await
        .unwrap();
    paid.iter().sum::<i64>() - refunded.iter().sum::<i64>()
}

/// Random histories of buying, upgrading, codes, trials, refunds and time passing: a quote's
/// price is the lowest allowed and never below 0, an upgrade's credit never exceeds what the
/// account paid, refunding an upgrade at once restores the time line before it, and the time
/// line never overlaps.
#[tokio::test]
async fn random_histories_keep_prices_credit_and_refunds_sound() {
    let (_dir, pool) = fixture().await;
    let plans = ["basic-month", "basic-year", "pro-month", "pro-year"];
    let coupons_typed = [None, Some("spring"), Some("five-off")];
    for seed in 0..24_u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let account = user(&pool, &format!("user{seed}")).await;
        let mut at = NOW + rng.random_range(0..40) * DAY;
        let mut paid: Vec<Order> = Vec::new();
        for _ in 0..14 {
            at += rng.random_range(0..20 * DAY);
            let plan = plans[rng.random_range(0..plans.len())];
            let coupon = coupons_typed[rng.random_range(0..coupons_typed.len())];
            match rng.random_range(0..7) {
                0 | 1 => {
                    let ask = ask(Kind::Plan, plan, 1, coupon);
                    if let Ok(quote) = quote(&pool, Some(account), &ask, at).await {
                        check_price(&quote);
                        let (order, _) = buy(&pool, account, &ask, at).await;
                        paid.push(order);
                    }
                }
                2 | 3 => {
                    let ask = ask(Kind::Upgrade, plan, 1, coupon);
                    let Ok(quote) = quote(&pool, Some(account), &ask, at).await else {
                        continue;
                    };
                    check_price(&quote);
                    let money = money_paid(&pool, account).await;
                    assert!(
                        quote.credit <= money,
                        "seed {seed}: credit {} beyond {money} paid",
                        quote.credit
                    );
                    let before = line(&pool, account).await;
                    let (order, _) = buy(&pool, account, &ask, at).await;
                    assert!(order.credit <= quote.credit, "seed {seed}");
                    if rng.random_bool(0.4) {
                        refund(&pool, order.id, order.amount, Effect::Full, at)
                            .await
                            .unwrap();
                        assert_eq!(line(&pool, account).await, before, "seed {seed}");
                    } else {
                        paid.push(order);
                    }
                }
                4 => {
                    let ask = ask(Kind::Codes, plan, rng.random_range(1..4), coupon);
                    if let Ok(quote) = quote(&pool, Some(account), &ask, at).await {
                        check_price(&quote);
                        assert_eq!(quote.amount, quote.price * quote.quantity);
                    }
                }
                5 => {
                    let _ = trials::start(
                        &pool,
                        &REGISTRY,
                        account,
                        PRODUCT,
                        "trial",
                        Actor::User,
                        gono_server_core::hooks::Client::Browser,
                        None,
                        at,
                    )
                    .await
                    .unwrap();
                    let grant = NewGrant::of(
                        REGISTRY.find(PRODUCT).unwrap(),
                        REGISTRY.find(PRODUCT).unwrap().plan(plan).unwrap(),
                        Source::Admin,
                        Actor::Admin,
                    );
                    if rng.random_bool(0.3) {
                        entitlements::grant(&pool, &REGISTRY, account, &grant, at)
                            .await
                            .unwrap();
                    }
                }
                _ => {
                    if paid.is_empty() {
                        continue;
                    }
                    let order = paid[rng.random_range(0..paid.len())].clone();
                    let effect =
                        [Effect::Full, Effect::Keep, Effect::Shrink][rng.random_range(0..3)];
                    let amount = if effect == Effect::Full {
                        order.amount
                    } else {
                        rng.random_range(0..=order.amount)
                    };
                    match refund(&pool, order.id, amount, effect, at).await {
                        Ok(_) if effect == Effect::Full => {
                            paid.retain(|other| other.id != order.id);
                        }
                        Ok(_)
                        | Err(
                            refunds::Refusal::Amount
                            | refunds::Refusal::UpgradeFirst(_)
                            | refunds::Refusal::NotPaid,
                        ) => {}
                        Err(refusal) => panic!("seed {seed}: {refusal:?}"),
                    }
                }
            }
            let periods = line(&pool, account).await;
            for pair in periods.windows(2) {
                assert!(pair[0].3 <= pair[1].2, "seed {seed}: overlap {periods:?}");
            }
            assert!(
                periods.iter().all(|period| period.2 < period.3),
                "seed {seed}"
            );
        }
    }
}

/// A quote's price is one of those allowed, no higher than any, and nothing is below 0.
fn check_price(quote: &Quote) {
    let allowed: Vec<i64> = [
        Some(quote.list),
        quote.offer,
        quote.kept,
        quote.coupon_price,
    ]
    .into_iter()
    .flatten()
    .collect();
    assert!(allowed.contains(&quote.price), "{quote:?}");
    assert!(
        allowed.iter().all(|price| quote.price <= *price),
        "{quote:?}"
    );
    assert!(
        quote.price >= 0 && quote.credit >= 0 && quote.amount >= 0,
        "{quote:?}"
    );
    assert_eq!(
        quote.amount,
        (quote.subtotal - quote.credit).max(0),
        "{quote:?}"
    );
}
