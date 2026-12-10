//! Paying through channels against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): order numbers, the pending orders the watcher checks, and refunds
//! asked of a channel, confirmed once.

use gono_server_core::{
    Username,
    audit::Actor,
    db::{self, Pool},
    orders::{self, Fulfilment, Kind, NewOrder, Order, Status},
    payment_refunds::{
        self, Completion, Confirmation, NewPaymentRefund, ReportedRefund, Status as RefundStatus,
    },
    products::{self, Products},
    refunds::{self, Effect, Refusal},
    users::{self, NewUser},
};

/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;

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

fn registry() -> Products {
    Products::from_toml(&format!(
        "{}\n[products.example-app.sale.prices.CNY]\nmonth = \"10\"\nyear = \"100\"\n",
        products::TESTING
    ))
    .unwrap()
}

async fn place(pool: &Pool, user_id: i64, plan: &str, channel: &str, at: i64) -> Order {
    orders::create(
        pool,
        &registry(),
        &NewOrder {
            user_id,
            product: "example-app",
            kind: Kind::Plan,
            plan,
            quantity: 1,
            currency: "CNY",
            coupon: None,
            channel,
        },
        at,
    )
    .await
    .unwrap()
    .unwrap()
}

async fn paid(pool: &Pool, user_id: i64, plan: &str, reference: &str) -> Order {
    let order = place(pool, user_id, plan, "example-pay", NOW).await;
    match orders::fulfil(pool, &registry(), order.id, reference, None, NOW)
        .await
        .unwrap()
    {
        Fulfilment::Paid { order, .. } => order,
        other => panic!("{other:?}"),
    }
}

fn ask<'a>(order: &'a Order, amount: i64, effect: Effect) -> NewPaymentRefund<'a> {
    NewPaymentRefund {
        order_id: order.id,
        channel: &order.channel,
        amount,
        currency: &order.currency,
        effect,
        reason: "asked by the buyer",
        actor: Actor::Admin,
    }
}

fn confirmed(channel_ref: &str) -> Confirmation<'_> {
    Confirmation {
        channel_ref,
        amount: None,
        effect: None,
        client_ip: None,
    }
}

#[tokio::test]
async fn orders_have_numbers_a_pay_window_and_checks() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let first = place(&pool, alice, "month", "example-pay", NOW).await;
    let second = place(&pool, alice, "year", "example-pay", NOW + 1).await;

    for order in [&first, &second] {
        let id = order.id.to_string();
        assert!(
            order.number.starts_with(&format!("G{id}")),
            "{}",
            order.number
        );
        assert_eq!(order.number.len(), 1 + id.len() + 8);
        assert!(
            order.number[1 + id.len()..]
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit()),
            "{}",
            order.number
        );
        assert_eq!(
            orders::by_number(&pool, &order.number)
                .await
                .unwrap()
                .as_ref(),
            Some(order)
        );
    }
    assert_ne!(first.number, second.number);
    assert_eq!(first.expires_at, Some(NOW + orders::PAY_SECS));
    assert_eq!(first.next_check_at, Some(NOW + orders::FIRST_CHECK_SECS));
    assert_eq!(first.checks, 0);
    assert_eq!(orders::by_number(&pool, "G0NOTHING").await.unwrap(), None);

    // The method it is paid with, and the QR code of one that shows it.
    assert!(
        orders::set_payment(&pool, first.id, "native", Some("weixin://wxpay/1"), NOW)
            .await
            .unwrap()
    );
    let first = orders::get(&pool, first.id).await.unwrap().unwrap();
    assert_eq!(first.pay_method.as_deref(), Some("native"));
    assert_eq!(first.pay_qr.as_deref(), Some("weixin://wxpay/1"));
    assert!(
        orders::set_payment(&pool, first.id, "", None, NOW)
            .await
            .is_err()
    );
    assert!(
        orders::set_payment(&pool, first.id, "native", Some(&"x".repeat(1025)), NOW)
            .await
            .is_err()
    );

    // Due in the order they wait; an order of nothing to pay never.
    let free = place(&pool, alice, "month", orders::FREE_CHANNEL, NOW).await;
    assert_eq!(free.next_check_at, None);
    assert!(orders::due(&pool, NOW, 10).await.unwrap().is_empty());
    let due = orders::due(&pool, NOW + 1000, 10).await.unwrap();
    let ids: Vec<i64> = due.iter().map(|order| order.id).collect();
    assert_eq!(ids, [first.id, second.id]);
    assert_eq!(orders::due(&pool, NOW + 1000, 1).await.unwrap().len(), 1);
    orders::checked(&pool, first.id, NOW + 5000).await.unwrap();
    let ids: Vec<i64> = orders::due(&pool, NOW + 1000, 10)
        .await
        .unwrap()
        .iter()
        .map(|order| order.id)
        .collect();
    assert_eq!(ids, [second.id]);
    assert_eq!(
        orders::get(&pool, first.id).await.unwrap().unwrap().checks,
        1
    );

    // Closed: not due, and no method set any more; a late payment opens it again.
    assert!(orders::close(&pool, second.id, NOW + 2000).await.unwrap());
    assert!(
        !orders::set_payment(&pool, second.id, "native", None, NOW)
            .await
            .unwrap()
    );
    assert!(
        !orders::due(&pool, NOW + 9000, 10)
            .await
            .unwrap()
            .iter()
            .any(|order| order.id == second.id)
    );
    assert!(orders::reopen(&pool, second.id, NOW + 3000).await.unwrap());
    assert!(!orders::reopen(&pool, second.id, NOW + 3000).await.unwrap());
    assert_eq!(
        orders::get(&pool, second.id).await.unwrap().unwrap().status,
        Status::Pending
    );
    let Fulfilment::Paid { order, .. } =
        orders::fulfil(&pool, &registry(), second.id, "tx-late", None, NOW + 3000)
            .await
            .unwrap()
    else {
        panic!("not paid");
    };
    assert_eq!(order.status, Status::Paid);
    assert_eq!(
        orders::by_channel_ref(&pool, "example-pay", "tx-late")
            .await
            .unwrap()
            .map(|order| order.id),
        Some(second.id)
    );
    assert_eq!(
        orders::by_channel_ref(&pool, "other-pay", "tx-late")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn a_refund_asked_of_a_channel_is_recorded_once_when_it_confirms() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let alice = user(&pool, "alice").await;
    let order = paid(&pool, alice, "year", "tx-1").await;

    let asked = payment_refunds::create(&pool, &ask(&order, 4_000, Effect::Keep), NOW)
        .await
        .unwrap();
    let id = asked.id.to_string();
    assert!(
        asked.number.starts_with(&format!("R{id}")),
        "{}",
        asked.number
    );
    assert_eq!(asked.number.len(), 1 + id.len() + 8);
    assert_eq!(asked.status, RefundStatus::Pending);
    assert_eq!(
        asked.next_check_at,
        Some(NOW + payment_refunds::FIRST_CHECK_SECS)
    );
    assert_eq!(
        payment_refunds::by_number(&pool, "example-pay", &asked.number)
            .await
            .unwrap()
            .as_ref(),
        Some(&asked)
    );
    assert_eq!(
        payment_refunds::by_number(&pool, "other-pay", &asked.number)
            .await
            .unwrap(),
        None
    );

    // Due, checked, due later.
    assert!(
        payment_refunds::due(&pool, NOW, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        payment_refunds::due(&pool, NOW + 300, 10).await.unwrap(),
        std::slice::from_ref(&asked)
    );
    payment_refunds::checked(&pool, asked.id, NOW + 900, NOW + 300)
        .await
        .unwrap();
    assert!(
        payment_refunds::due(&pool, NOW + 300, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        payment_refunds::get(&pool, asked.id)
            .await
            .unwrap()
            .unwrap()
            .checks,
        1
    );

    // Confirmed: recorded with the channel's id; again: nothing.
    let Completion::Recorded(refund) =
        payment_refunds::complete(&pool, &products, asked.id, &confirmed("rf-1"), NOW + 400)
            .await
            .unwrap()
    else {
        panic!("not recorded");
    };
    assert_eq!(refund.amount, 4_000);
    assert_eq!(refund.effect, Effect::Keep);
    assert_eq!(refund.channel_ref.as_deref(), Some("rf-1"));
    assert_eq!(
        payment_refunds::complete(&pool, &products, asked.id, &confirmed("rf-1"), NOW + 500)
            .await
            .unwrap(),
        Completion::Already
    );
    let done = payment_refunds::get(&pool, asked.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, RefundStatus::Done);
    assert_eq!(done.refund_id, Some(refund.id));
    assert_eq!(done.next_check_at, None);
    assert_eq!(refunds::of_order(&pool, order.id).await.unwrap().len(), 1);

    // A second request that the channel reports with the first one's id is the same refund.
    let again = payment_refunds::create(&pool, &ask(&order, 1_000, Effect::Keep), NOW)
        .await
        .unwrap();
    assert_eq!(
        payment_refunds::complete(&pool, &products, again.id, &confirmed("rf-1"), NOW + 600)
            .await
            .unwrap(),
        Completion::Already
    );
    assert_eq!(refunds::of_order(&pool, order.id).await.unwrap().len(), 1);

    // Refused by the channel: failed, with its message cut; not pending any more.
    let refused = payment_refunds::create(&pool, &ask(&order, 1_000, Effect::Keep), NOW)
        .await
        .unwrap();
    let long = "余额不足".repeat(40);
    assert!(
        payment_refunds::fail(&pool, refused.id, &long, NOW)
            .await
            .unwrap()
    );
    assert!(
        !payment_refunds::fail(&pool, refused.id, "again", NOW)
            .await
            .unwrap()
    );
    let failed = payment_refunds::get(&pool, refused.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.status, RefundStatus::Failed);
    assert!(failed.message.as_deref().unwrap().len() <= 255);
    assert_eq!(failed.next_check_at, None);
}

#[tokio::test]
async fn a_confirmed_refund_that_cannot_be_recorded_is_settled_by_hand() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let alice = user(&pool, "alice").await;
    let order = paid(&pool, alice, "month", "tx-2").await;
    let asked = payment_refunds::create(&pool, &ask(&order, 1_000, Effect::Full), NOW)
        .await
        .unwrap();
    // Meanwhile refunded in full here.
    refunds::refund(
        &pool,
        &products,
        &refunds::NewRefund {
            order_id: order.id,
            amount: 1_000,
            effect: Effect::Full,
            reason: "by hand",
            actor: Actor::Cli,
            origin: refunds::Origin::Admin,
            admin: None,
            channel_ref: None,
            client_ip: None,
        },
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    // The engine's record is refused and the request stays pending; done by hand then.
    assert_eq!(
        payment_refunds::complete(&pool, &products, asked.id, &confirmed("rf-2"), NOW)
            .await
            .unwrap(),
        Completion::Refused(Refusal::NotPaid)
    );
    assert_eq!(
        payment_refunds::get(&pool, asked.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        RefundStatus::Pending
    );
    assert!(
        payment_refunds::done_unrecorded(&pool, asked.id, "rf-2", "refunded here already", NOW)
            .await
            .unwrap()
    );
    assert!(
        !payment_refunds::done_unrecorded(&pool, asked.id, "rf-2", "again", NOW)
            .await
            .unwrap()
    );
    let done = payment_refunds::get(&pool, asked.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, RefundStatus::Done);
    assert_eq!(done.channel_ref.as_deref(), Some("rf-2"));
    assert_eq!(done.refund_id, None);
    assert_eq!(done.message.as_deref(), Some("refunded here already"));
    assert_eq!(refunds::of_order(&pool, order.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_refund_made_at_the_channel_is_recorded_once() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let alice = user(&pool, "alice").await;
    let order = paid(&pool, alice, "year", "tx-3").await;
    let reported = ReportedRefund {
        number: Some("console-7"),
        channel_ref: "rf-console",
        amount: 2_500,
        effect: Effect::Keep,
        reason: "refunded at the channel",
        origin: refunds::Origin::Channel,
    };
    let Completion::Recorded(refund) =
        payment_refunds::record_reported(&pool, &products, &order, &reported, NOW)
            .await
            .unwrap()
    else {
        panic!("not recorded");
    };
    assert_eq!(refund.amount, 2_500);
    assert_eq!(refund.actor, "server");
    // Again, by its id or by its number.
    for again in [
        reported,
        ReportedRefund {
            number: None,
            ..reported
        },
        ReportedRefund {
            channel_ref: "rf-other",
            ..reported
        },
    ] {
        assert_eq!(
            payment_refunds::record_reported(&pool, &products, &order, &again, NOW)
                .await
                .unwrap(),
            Completion::Already
        );
    }
    let kept = payment_refunds::of_order(&pool, order.id).await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].number, "console-7");
    assert_eq!(kept[0].status, RefundStatus::Done);
    assert_eq!(kept[0].refund_id, Some(refund.id));

    // Without a number of its own: a number of the row's id.
    let Completion::Recorded(_) = payment_refunds::record_reported(
        &pool,
        &products,
        &order,
        &ReportedRefund {
            number: None,
            channel_ref: "rf-console-2",
            amount: 500,
            ..reported
        },
        NOW,
    )
    .await
    .unwrap() else {
        panic!("not recorded");
    };
    let kept = payment_refunds::of_order(&pool, order.id).await.unwrap();
    assert_eq!(kept[1].number, format!("X{}", kept[1].id));

    // More than the payment has left: refused, nothing kept.
    assert_eq!(
        payment_refunds::record_reported(
            &pool,
            &products,
            &order,
            &ReportedRefund {
                number: Some("console-9"),
                channel_ref: "rf-console-9",
                amount: 1_000_000,
                ..reported
            },
            NOW,
        )
        .await
        .unwrap(),
        Completion::Refused(Refusal::Amount)
    );
    assert_eq!(
        payment_refunds::of_order(&pool, order.id)
            .await
            .unwrap()
            .len(),
        2
    );
}
