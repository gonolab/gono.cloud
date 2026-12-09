//! Organizations (template T6) against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): invitations, members and the payer, seats that give members licences
//! and services as if they held the entitlement, an organization's postpaid bill that carries its
//! members' usage, deletion that settles first, and the template's sample configuration.

use std::sync::{Arc, LazyLock};

use gono_server_core::{
    Error, RelPath, Username,
    audit::{self, Actor},
    bills::{self, State},
    config::QuotaConfig,
    credits::{self, By, Limit},
    db::{self, Pool},
    deletion::{self, Blocker},
    devices::{Device, EndpointId, NewDevice, Registration},
    entitlements::{self, Issued, LicenceSettings, NewGrant, Source, Via, add_months},
    events::{self, Event},
    licence::LicenceKey,
    login_flows::{self, DevicePoll},
    meta::{DiskStat, MetaStore},
    metering::{self, Count, Meter},
    orders::{self, Fulfilment},
    organizations::{self, Followed, INVITE_SECS, Refusal, SeatEnd},
    products::Products,
    quota::{self, Quotas, Reason},
    quotes::{self, Ask, Kind},
    service_grants,
    services::{Service, Services},
    users::{self, NewUser},
};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use secrecy::ExposeSecret as _;

const DAY: i64 = 86_400;
const HOUR: i64 = 3600;
const GB: u64 = 1_000_000_000;
/// 2027-01-10 00:00 UTC, 08:00 in China.
const NOW: i64 = 1_799_539_200;

/// A team product sold to organizations, whose tiers open the web files and WebDAV, and a solo
/// product that is not.
static TEAM: LazyLock<Products> = LazyLock::new(|| team(3));

fn team(seats: i64) -> Products {
    Products::from_toml(&team_toml(seats)).unwrap()
}

fn team_toml(seats: i64) -> String {
    format!(
        r#"
[products.team]
name = "Team"
class = "licence-only"
organizations = true
member_devices = 2
seats = {seats}
services = ["files", "webdav"]

[products.team.tiers.team]
rank = 1

[products.team.tiers.business]
rank = 2
seats = 5
services = ["s3"]

[products.team.plans.team-month]
tier = "team"
months = 1

[products.team.plans.business-month]
tier = "business"
months = 1

[products.team.sale.prices.CNY]
team-month = "100"
business-month = "200"

[products.team.sale.seat_prices.CNY]
team = "30"
business = "60"

[products.solo]
name = "Solo"
class = "licence-only"

[products.solo.plans.month]
months = 1

[products.solo.sale.prices.CNY]
month = "10"
"#
    )
}

/// A metered product whose funded usage opens the server's services.
static METERED: LazyLock<Products> = LazyLock::new(|| {
    Products::from_toml(
        r#"
[products.metered]
name = "Metered"
class = "licence-only"
services = ["files", "webdav", "s3", "relay"]

[products.metered.plans.month]
months = 1

[products.metered.plans.credits-50]
credits = true

[products.metered.sale]
utc_offset = "+08:00"

[products.metered.sale.prices.CNY]
month = "10"
credits-50 = "50"

[products.metered.meters.relay_bytes]
unit = "1 GB"
prices.CNY = "0.80"
"#,
    )
    .unwrap()
});

async fn fixture() -> (tempfile::TempDir, Pool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    (dir, pool)
}

/// An account with every switch off.
async fn user(pool: &Pool, name: &str) -> i64 {
    let username = Username::new(name).unwrap();
    users::create(
        pool,
        &NewUser {
            username: &username,
            display_name: name,
            password_hash: "x",
            is_admin: false,
            services: Services::NONE,
        },
        |_| Ok(()),
    )
    .await
    .unwrap()
}

/// The services account `user_id` may use now.
async fn services(pool: &Pool, user_id: i64) -> Services {
    users::by_id(pool, user_id).await.unwrap().unwrap().services
}

fn of(list: &[Service]) -> Services {
    list.iter().fold(Services::NONE, |services, service| {
        services.with(*service, true)
    })
}

fn by() -> By<'static> {
    Actor::Cli.into()
}

/// The member `user_id` accepts a new invitation of organization `org_id`.
async fn join(pool: &Pool, org_id: i64, user_id: i64, at: i64) {
    let invitation = organizations::invite(pool, org_id, &by(), at)
        .await
        .unwrap()
        .unwrap();
    organizations::accept(pool, &invitation.code, user_id, &by(), at)
        .await
        .unwrap()
        .unwrap();
}

async fn grant(pool: &Pool, products: &Products, user_id: i64, product: &str, plan: &str) {
    let (product, plan) = products.plan(product, plan).unwrap();
    entitlements::grant(
        pool,
        products,
        user_id,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
}

/// Registers a device of the team product with the key of `seed` for `user_id`.
async fn register(pool: &Pool, user_id: i64, seed: u8) -> Device {
    let pair = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
    let new = NewDevice {
        endpoint_id: EndpointId::from_slice(pair.public_key().as_ref()).unwrap(),
        product: "team".to_owned(),
        platform: "macos".to_owned(),
        name: format!("Mac {seed}"),
        version: "1.0.0".to_owned(),
    };
    let (flow, _) = login_flows::create_device(pool, &new, NOW)
        .await
        .unwrap()
        .unwrap();
    let poll = flow.poll_token.expose_secret();
    let found = login_flows::find(pool, flow.login_token.expose_secret(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(
        login_flows::grant(pool, found.id, user_id, None, NOW)
            .await
            .unwrap()
    );
    assert!(matches!(
        login_flows::device_poll(pool, poll, NOW).await.unwrap(),
        DevicePoll::Granted { .. }
    ));
    let (_, registration) = login_flows::complete_device(pool, &TEAM, poll, NOW)
        .await
        .unwrap()
        .done()
        .unwrap();
    let Registration::Registered { device, .. } = registration else {
        panic!("not registered: {registration:?}");
    };
    *device
}

async fn issue(pool: &Pool, device: &Device, now: i64) -> Issued {
    entitlements::issue(
        pool,
        &TEAM,
        &LicenceKey::from_seed("test-1", &[42; 32]),
        &LicenceSettings {
            issuer: "https://cloud.example.com".to_owned(),
            lifetime: 30 * DAY,
            renew_after: 7 * DAY,
            grace: 0,
        },
        device,
        None,
        now,
    )
    .await
    .unwrap()
}

async fn audited(pool: &Pool, user_id: i64, kind: &str) -> usize {
    audit::list(pool, Some(user_id), None, 1000)
        .await
        .unwrap()
        .iter()
        .filter(|record| record.kind == kind)
        .count()
}

#[tokio::test]
async fn members_join_by_invitation_and_leave() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let carol = user(&pool, "carol").await;
    let acme = organizations::create(&pool, " Acme ", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(acme.name, "Acme");
    assert_eq!(acme.payer_id, alice);
    assert_eq!(
        organizations::create(&pool, "Other", alice, &by(), NOW)
            .await
            .unwrap(),
        Err(Refusal::InOrganization)
    );
    assert_eq!(
        organizations::create(&pool, " ", bob, &by(), NOW)
            .await
            .unwrap(),
        Err(Refusal::Name)
    );
    // The holder is an account nobody signs in as, left out of the list of accounts.
    let holder = users::by_id(&pool, acme.holder_id).await.unwrap().unwrap();
    assert!(!holder.enabled);
    let listed: Vec<String> = users::list(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|user| user.username.to_string())
        .collect();
    assert_eq!(listed, ["alice", "bob", "carol"]);
    assert_eq!(
        organizations::of_holder(&pool, acme.holder_id)
            .await
            .unwrap()
            .map(|organization| organization.id),
        Some(acme.id)
    );
    let membership = organizations::of_user(&pool, alice).await.unwrap().unwrap();
    assert!(membership.payer);
    // Mail for the holder goes to the payer.
    assert_eq!(
        users::addressee(&pool, acme.holder_id).await.unwrap(),
        Some(("alice".to_owned(), None))
    );

    // An invitation is used once, before it expires.
    let invitation = organizations::invite(&pool, acme.id, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(invitation.expires_at, NOW + INVITE_SECS);
    let typed = organizations::format_code(&invitation.code).to_lowercase();
    organizations::accept(&pool, &typed, bob, &by(), NOW + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        organizations::accept(&pool, &invitation.code, carol, &by(), NOW + 2)
            .await
            .unwrap(),
        Err(Refusal::Used)
    );
    assert_eq!(
        organizations::accept(&pool, "0000-0000-0000", carol, &by(), NOW)
            .await
            .unwrap(),
        Err(Refusal::UnknownCode)
    );
    let late = organizations::invite(&pool, acme.id, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        organizations::accept(&pool, &late.code, carol, &by(), NOW + INVITE_SECS)
            .await
            .unwrap(),
        Err(Refusal::Expired)
    );
    // A withdrawn invitation is gone; the expired one waits to be cleaned up.
    let withdrawn = organizations::invite(&pool, acme.id, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(
        organizations::withdraw(&pool, acme.id, withdrawn.id)
            .await
            .unwrap()
    );
    assert_eq!(
        organizations::accept(&pool, &withdrawn.code, carol, &by(), NOW)
            .await
            .unwrap(),
        Err(Refusal::UnknownCode)
    );
    let open: Vec<i64> = organizations::invitations(&pool, acme.id)
        .await
        .unwrap()
        .iter()
        .map(|invitation| invitation.id)
        .collect();
    assert_eq!(open, [late.id]);
    // The holder joins nothing.
    let other = organizations::create(&pool, "Other", carol, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    let to_other = organizations::invite(&pool, other.id, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        organizations::accept(&pool, &to_other.code, acme.holder_id, &by(), NOW)
            .await
            .unwrap(),
        Err(Refusal::Holder)
    );
    // An account is in one organization at a time.
    assert_eq!(
        organizations::accept(&pool, &to_other.code, bob, &by(), NOW)
            .await
            .unwrap(),
        Err(Refusal::InOrganization)
    );
    let members: Vec<String> = organizations::members(&pool, acme.id)
        .await
        .unwrap()
        .into_iter()
        .map(|member| member.username)
        .collect();
    assert_eq!(members, ["alice", "bob"]);

    // The payer cannot leave; a member can, or is removed.
    assert_eq!(
        organizations::leave(&pool, acme.id, alice, &by(), false, NOW)
            .await
            .unwrap(),
        Err(Refusal::Payer)
    );
    organizations::leave(&pool, acme.id, bob, &Actor::User.into(), false, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(audited(&pool, bob, "organization.left").await, 1);
    assert!(organizations::of_user(&pool, bob).await.unwrap().is_none());
    assert_eq!(
        organizations::leave(&pool, acme.id, bob, &by(), true, NOW)
            .await
            .unwrap(),
        Err(Refusal::NotMember)
    );

    // Renamed, the holder's display name follows.
    organizations::rename(&pool, acme.id, "Acme Ltd", &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    let holder = users::by_id(&pool, acme.holder_id).await.unwrap().unwrap();
    assert_eq!(holder.display_name, "Acme Ltd");

    // The trim removes invitations a month after they expired.
    let cleaned = NOW + INVITE_SECS + 31 * DAY;
    organizations::trim(&pool, &TEAM, cleaned).await.unwrap();
    assert!(
        organizations::invitations(&pool, acme.id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn seats_give_members_licences_and_services() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let carol = user(&pool, "carol").await;
    let dave = user(&pool, "dave").await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    join(&pool, acme.id, bob, NOW).await;
    join(&pool, acme.id, carol, NOW).await;
    let assign = |product: &'static str, user_id: i64, at: i64| {
        let pool = pool.clone();
        async move {
            organizations::assign(&pool, &TEAM, acme.id, product, user_id, &by(), at)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        assign("solo", bob, NOW).await,
        Err(Refusal::NotForOrganizations)
    );
    assert_eq!(assign("team", bob, NOW).await, Err(Refusal::NotHeld));

    // The organization buys what is sold to organizations, but no codes.
    let holder = Some(acme.holder_id);
    let ask = |product, kind, plan| Ask {
        product,
        kind,
        plan,
        quantity: 1,
        currency: "CNY",
        coupon: None,
    };
    let quote = |ask: Ask<'static>| {
        let pool = pool.clone();
        async move {
            quotes::quote(&pool, &TEAM, holder, &ask, NOW)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        quote(ask("solo", Kind::Plan, "month")).await,
        Err(quotes::Refusal::Organization)
    );
    assert_eq!(
        quote(ask("team", Kind::Codes, "team-month")).await,
        Err(quotes::Refusal::Organization)
    );
    let bought = quote(ask("team", Kind::Plan, "team-month")).await.unwrap();
    assert_eq!(bought.amount, 10_000);
    grant(&pool, &TEAM, acme.holder_id, "team", "team-month").await;
    let holdings = organizations::holdings(&pool, &TEAM, &acme, NOW)
        .await
        .unwrap();
    assert_eq!(holdings.len(), 1);
    assert_eq!(
        (holdings[0].entitlement.seats, holdings[0].assigned),
        (3, 0)
    );

    // A seat gives its member the product's services and licences, with the devices of a
    // member's seat.
    assert_eq!(services(&pool, bob).await, Services::NONE);
    assign("team", bob, NOW).await.unwrap();
    assert_eq!(assign("team", bob, NOW).await, Err(Refusal::Assigned));
    assert_eq!(assign("team", dave, NOW).await, Err(Refusal::NotMember));
    assert_eq!(audited(&pool, bob, "organization.seat_assigned").await, 1);
    assert_eq!(
        services(&pool, bob).await,
        of(&[Service::Files, Service::Webdav])
    );
    let grants = service_grants::of_user(&pool, bob).await.unwrap();
    assert!(
        grants
            .iter()
            .all(|grant| grant.organization.as_deref() == Some("Acme"))
    );
    let effective = entitlements::effective(&pool, &TEAM, bob, "team", 0, NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(&effective.via, Via::Seat { name, .. } if name == "Acme"));
    assert_eq!(effective.entitlement.user_id, bob);
    assert_eq!(effective.entitlement.seats, 2);
    let view = entitlements::product_view(&pool, &TEAM, bob, "team", NOW)
        .await
        .unwrap();
    assert_eq!(view.organization.as_deref(), Some("Acme"));
    // The member's own list of entitlements has none of its own.
    assert!(
        entitlements::list(&pool, &TEAM, bob, NOW)
            .await
            .unwrap()
            .is_empty()
    );
    let first = register(&pool, bob, 1).await;
    let second = register(&pool, bob, 2).await;
    let third = register(&pool, bob, 3).await;
    let Issued::Licence { licence, .. } = issue(&pool, &first, NOW).await else {
        panic!("no licence for the seat");
    };
    assert_eq!(licence.expires_at, NOW + 30 * DAY);
    assert!(matches!(
        issue(&pool, &second, NOW).await,
        Issued::Licence { .. }
    ));
    assert!(matches!(
        issue(&pool, &third, NOW).await,
        Issued::TooManyDevices(_)
    ));

    // Seats run out; the payer may take one too.
    assign("team", carol, NOW + 1).await.unwrap();
    assign("team", alice, NOW + 2).await.unwrap();
    join(&pool, acme.id, dave, NOW).await;
    assert_eq!(assign("team", dave, NOW).await, Err(Refusal::NoSeat));

    // A member's own entitlement of a higher tier wins over its seat.
    grant(&pool, &TEAM, carol, "team", "business-month").await;
    let own = entitlements::effective(&pool, &TEAM, carol, "team", 0, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(own.via, Via::Own);
    assert_eq!(own.entitlement.tier, "business");
    assert_eq!(
        services(&pool, carol).await,
        of(&[Service::Files, Service::Webdav, Service::S3])
    );

    // Taking the seat back closes the services at once; the licence runs to its end.
    assert!(
        organizations::unassign(&pool, acme.id, "team", bob, &by(), NOW + 10)
            .await
            .unwrap()
    );
    assert_eq!(services(&pool, bob).await, Services::NONE);
    assert!(matches!(
        issue(&pool, &first, NOW + 10).await,
        Issued::NotEntitled
    ));
    // The freed seat returns to the pool.
    assign("team", dave, NOW + 11).await.unwrap();

    // A lapsed entitlement keeps its assignments; its members lose the services.
    let lapsed = add_months(NOW, 1);
    assert_eq!(organizations::trim(&pool, &TEAM, lapsed).await.unwrap(), 0);
    service_grants::refresh_due(&pool, &TEAM, lapsed, 100)
        .await
        .unwrap();
    assert_eq!(services(&pool, dave).await, Services::NONE);
    assert_eq!(
        organizations::assignments(&pool, acme.id)
            .await
            .unwrap()
            .len(),
        3
    );
    // A member who leaves takes no seat along.
    organizations::leave(&pool, acme.id, carol, &by(), true, lapsed)
        .await
        .unwrap()
        .unwrap();
    let assigned: Vec<String> = organizations::assignments(&pool, acme.id)
        .await
        .unwrap()
        .into_iter()
        .map(|assignment| assignment.username)
        .collect();
    assert_eq!(assigned, ["alice", "dave"]);
}

#[tokio::test]
async fn seats_beyond_a_smaller_tier_are_freed() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    let mut members = vec![alice];
    for name in ["bob", "carol", "dave"] {
        let member = user(&pool, name).await;
        join(&pool, acme.id, member, NOW).await;
        members.push(member);
    }
    // Five seats of the business month, then three of the team month.
    grant(&pool, &TEAM, acme.holder_id, "team", "team-month").await;
    grant(&pool, &TEAM, acme.holder_id, "team", "business-month").await;
    for (at, member) in (NOW..).zip(&members) {
        organizations::assign(&pool, &TEAM, acme.id, "team", *member, &by(), at)
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(
        organizations::trim(&pool, &TEAM, NOW + 10).await.unwrap(),
        0
    );
    let first = add_months(NOW, 1);
    assert_eq!(organizations::trim(&pool, &TEAM, first).await.unwrap(), 1);
    let assigned: Vec<String> = organizations::assignments(&pool, acme.id)
        .await
        .unwrap()
        .into_iter()
        .map(|assignment| assignment.username)
        .collect();
    assert_eq!(assigned, ["alice", "bob", "carol"]);
    assert_eq!(
        audited(&pool, members[3], "organization.seat_removed").await,
        1
    );
    // Lapsed, they stay.
    let second = add_months(first, 1);
    assert_eq!(organizations::trim(&pool, &TEAM, second).await.unwrap(), 0);
}

#[tokio::test]
async fn a_lapsed_organization_keeps_the_assignments_of_its_add_on_seats() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    let mut members = vec![alice];
    for name in ["bob", "carol", "dave", "erin"] {
        let member = user(&pool, name).await;
        join(&pool, acme.id, member, NOW).await;
        members.push(member);
    }
    // Three seats of the team month and two add-on seats until its end.
    grant(&pool, &TEAM, acme.holder_id, "team", "team-month").await;
    let ends = add_months(NOW, 1);
    sqlx::query(
        "UPDATE entitlements SET extra_seats = 2, extra_seats_until = ? WHERE user_id = ? \
         AND product = 'team'",
    )
    .bind(ends)
    .bind(acme.holder_id)
    .execute(&pool)
    .await
    .unwrap();
    for (at, member) in (NOW..).zip(&members) {
        organizations::assign(&pool, &TEAM, acme.id, "team", *member, &by(), at)
            .await
            .unwrap()
            .unwrap();
    }
    // Lapsed with its add-on seats: the five assignments stay, to count again when it is
    // renewed with them.
    assert_eq!(organizations::trim(&pool, &TEAM, ends).await.unwrap(), 0);
    assert_eq!(
        organizations::assignments(&pool, acme.id)
            .await
            .unwrap()
            .len(),
        5
    );
}

#[tokio::test]
async fn deleting_the_payer_waits_and_dissolving_settles() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    join(&pool, acme.id, bob, NOW).await;
    let name = |name: &str| Username::new(name).unwrap();

    // The payer is refused, the holder too; a member just leaves.
    let review = deletion::review(&pool, &TEAM, alice, 10, NOW)
        .await
        .unwrap();
    assert_eq!(
        review.blockers,
        [Blocker::PaysForOrganization {
            name: "Acme".to_owned()
        }]
    );
    assert!(matches!(
        users::delete(&pool, &name("alice"), Actor::Cli, None).await,
        Err(Error::PaysForOrganization(..))
    ));
    let holder = users::by_id(&pool, acme.holder_id).await.unwrap().unwrap();
    assert!(matches!(
        users::delete(&pool, &holder.username, Actor::Cli, None).await,
        Err(Error::OrganizationHolder(..))
    ));

    // Handed over, the old payer may go.
    organizations::set_payer(&pool, acme.id, bob, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(audited(&pool, bob, "organization.payer_changed").await, 1);
    assert!(
        deletion::review(&pool, &TEAM, alice, 10, NOW)
            .await
            .unwrap()
            .blockers
            .is_empty()
    );
    users::delete(&pool, &name("alice"), Actor::Cli, None)
        .await
        .unwrap();
    let members: Vec<i64> = organizations::members(&pool, acme.id)
        .await
        .unwrap()
        .iter()
        .map(|member| member.user_id)
        .collect();
    assert_eq!(members, [bob]);

    // The organization's order outlives it anonymized.
    let order = orders::create(
        &pool,
        &TEAM,
        &orders::NewOrder {
            user_id: acme.holder_id,
            product: "team",
            kind: Kind::Plan,
            plan: "team-month",
            quantity: 1,
            currency: "CNY",
            coupon: None,
            channel: "example-pay",
        },
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    let Fulfilment::Paid { .. } = orders::fulfil(&pool, &TEAM, order.id, "T-1", None, NOW)
        .await
        .unwrap()
    else {
        panic!("not paid");
    };
    organizations::dissolve(&pool, acme.id, &by(), NOW + 1)
        .await
        .unwrap()
        .unwrap();
    assert!(organizations::get(&pool, acme.id).await.unwrap().is_none());
    assert!(organizations::of_user(&pool, bob).await.unwrap().is_none());
    assert!(users::by_id(&pool, acme.holder_id).await.unwrap().is_none());
    let kept = orders::get(&pool, order.id).await.unwrap().unwrap();
    assert!(kept.user_id < 0);
    assert_eq!(audited(&pool, bob, "organization.dissolved").await, 1);
}

#[tokio::test]
async fn an_organizations_bill_carries_its_members_usage() {
    let (_dir, pool) = fixture().await;
    let products = &*METERED;
    metering::keep_services(&pool, products).await.unwrap();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let alone = services(&pool, bob).await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    join(&pool, acme.id, bob, NOW).await;
    // No credits for organizations.
    assert_eq!(
        quotes::quote(
            &pool,
            products,
            Some(acme.holder_id),
            &Ask {
                product: "metered",
                kind: Kind::Plan,
                plan: "credits-50",
                quantity: 1,
                currency: "CNY",
                coupon: None,
            },
            NOW
        )
        .await
        .unwrap(),
        Err(quotes::Refusal::Organization)
    );
    credits::set_currency(
        &pool,
        acme.holder_id,
        "metered",
        "CNY",
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    credits::set_postpaid(
        &pool,
        acme.holder_id,
        "metered",
        true,
        Some(5000),
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    // The postpaid organization funds its members' metered services.
    assert_eq!(services(&pool, bob).await, Services::ALL);
    assert_eq!(services(&pool, alice).await, Services::ALL);

    // Bob's relaying goes on the organization's bill.
    let hour = metering::hour_of(NOW);
    metering::flush(
        &pool,
        "a",
        hour,
        &[Count {
            user_id: bob,
            service: Service::Relay,
            product: "metered".into(),
            meter: Meter::RelayBytes,
            amount: 10 * GB,
        }],
    )
    .await
    .unwrap();
    metering::charge(&pool, products, hour + HOUR + metering::SETTLE_SECS, 100)
        .await
        .unwrap();
    assert!(
        bills::of_user(&pool, bob, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let bill = bills::of_user(&pool, acme.holder_id, Some("metered"), 10)
        .await
        .unwrap()
        .remove(0);
    assert_eq!((bill.amount, bill.state), (800, State::Open));

    // Overdue, the members fall to their free tier; dissolving waits for the payment.
    let (_, end) = metering::month_of(NOW, 8 * HOUR);
    let issued_at = end + bills::ISSUE_AFTER_SECS;
    bills::issue_due(&pool, products, 7, issued_at, 10)
        .await
        .unwrap();
    let overdue_at = issued_at + 7 * DAY;
    bills::mark_overdue(&pool, products, overdue_at, 10)
        .await
        .unwrap();
    let limited = credits::get(&pool, acme.holder_id, "metered")
        .await
        .unwrap()
        .unwrap()
        .limit();
    assert_eq!(limited, Some(Limit::Overdue));
    // The organization's free tier.
    assert_eq!(services(&pool, bob).await, of(&[Service::Direct]));
    assert_eq!(
        organizations::dissolve(&pool, acme.id, &by(), overdue_at)
            .await
            .unwrap(),
        Err(Refusal::UnpaidBill)
    );
    // The payer pays it for the organization.
    let order = bills::order(
        &pool,
        products,
        acme.holder_id,
        &bill.number,
        "example-pay",
        None,
        overdue_at,
    )
    .await
    .unwrap()
    .unwrap();
    orders::fulfil(&pool, products, order.id, "T-1", None, overdue_at + 60)
        .await
        .unwrap();
    assert_eq!(services(&pool, bob).await, Services::ALL);
    organizations::dissolve(&pool, acme.id, &by(), overdue_at + 120)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(services(&pool, bob).await, alone);
    let paid = bills::get(&pool, bill.id).await.unwrap().unwrap();
    assert_eq!(paid.state, State::Paid);
    assert!(paid.user_id < 0);
}

/// An organization's overdue bill takes its members' metered services to their free tier only
/// (D15, design 6.2): a seat keeps what the organization's entitlement grants.
#[tokio::test]
async fn an_overdue_organization_bill_leaves_its_seats() {
    let (_dir, pool) = fixture().await;
    let products = Products::from_toml(&format!(
        "{}\n[products.metered]\nname = \"Metered\"\nclass = \"licence-only\"\n\
         services = [\"s3\", \"relay\"]\n[products.metered.plans.credits-50]\n\
         credits = true\n[products.metered.sale]\nutc_offset = \"+08:00\"\n\
         [products.metered.sale.prices.CNY]\ncredits-50 = \"50\"\n\
         [products.metered.meters.relay_bytes]\nunit = \"1 GB\"\nprices.CNY = \"0.80\"\n",
        team_toml(3)
    ))
    .unwrap();
    metering::keep_services(&pool, &products).await.unwrap();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    join(&pool, acme.id, bob, NOW).await;
    let (product, plan) = products.plan("team", "team-month").unwrap();
    entitlements::grant(
        &pool,
        &products,
        acme.holder_id,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
    organizations::assign(&pool, &products, acme.id, "team", bob, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    let seat = of(&[Service::Files, Service::Webdav]);
    assert_eq!(services(&pool, bob).await, seat);
    credits::set_currency(
        &pool,
        acme.holder_id,
        "metered",
        "CNY",
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    credits::set_postpaid(
        &pool,
        acme.holder_id,
        "metered",
        true,
        None,
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(services(&pool, bob).await, Services::ALL);
    let hour = metering::hour_of(NOW);
    metering::flush(
        &pool,
        "a",
        hour,
        &[Count {
            user_id: bob,
            service: Service::Relay,
            product: "metered".into(),
            meter: Meter::RelayBytes,
            amount: 10 * GB,
        }],
    )
    .await
    .unwrap();
    metering::charge(&pool, &products, hour + HOUR + metering::SETTLE_SECS, 100)
        .await
        .unwrap();
    // The seat's month runs past the bill's due date.
    let (_, end) = metering::month_of(NOW, 8 * HOUR);
    let issued_at = end + bills::ISSUE_AFTER_SECS;
    bills::issue_due(&pool, &products, 7, issued_at, 10)
        .await
        .unwrap();
    let overdue_at = issued_at + DAY;
    sqlx::query("UPDATE bills SET due_at = ? WHERE user_id = ?")
        .bind(overdue_at)
        .bind(acme.holder_id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        bills::mark_overdue(&pool, &products, overdue_at, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(services(&pool, bob).await, seat.with(Service::Direct, true));
    assert!(
        credits::unfunded_among(&pool, &[bob])
            .await
            .unwrap()
            .is_empty()
    );
}

/// An issued bill of `user_id` for the `metered` product of `amount`, due at `due_at`.
async fn issued_bill(pool: &Pool, user_id: i64, amount: i64, due_at: i64) {
    let mut tx = db::begin_immediate(pool).await.unwrap();
    let id = db::next_id(&mut tx, "bills").await.unwrap();
    sqlx::query(
        "INSERT INTO bills (id, number, user_id, product, currency, period_start, period_end, \
         amount, state, issued_at, due_at, created_at, updated_at) \
         VALUES (?, ?, ?, 'metered', 'CNY', ?, ?, ?, 'issued', ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(format!("{}{id:06}", bills::NUMBER_PREFIX))
    .bind(user_id)
    .bind(due_at - 40 * DAY)
    .bind(due_at - 10 * DAY)
    .bind(amount)
    .bind(due_at - 7 * DAY)
    .bind(due_at)
    .bind(due_at - 7 * DAY)
    .bind(due_at - 7 * DAY)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn only_the_billing_account_that_pays_closes_metered_services_when_overdue() {
    let (_dir, pool) = fixture().await;
    let products = &*METERED;
    metering::keep_services(&pool, products).await.unwrap();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let carol = user(&pool, "carol").await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    join(&pool, acme.id, bob, NOW).await;
    join(&pool, acme.id, carol, NOW).await;
    for user_id in [acme.holder_id, bob, carol] {
        credits::set_currency(&pool, user_id, "metered", "CNY", Actor::Admin.into(), NOW)
            .await
            .unwrap()
            .unwrap();
    }
    credits::set_postpaid(
        &pool,
        acme.holder_id,
        "metered",
        true,
        None,
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(services(&pool, carol).await, Services::ALL);

    // Carol's own bill of before she joined turns overdue: the organization pays her usage now,
    // so her metered services stay open.
    let due = NOW + DAY;
    issued_bill(&pool, carol, 500, due).await;
    let overdue = bills::mark_overdue(&pool, products, due, 10).await.unwrap();
    assert_eq!(overdue.len(), 1);
    assert_eq!(
        credits::get(&pool, carol, "metered")
            .await
            .unwrap()
            .unwrap()
            .limit(),
        Some(Limit::Overdue)
    );
    assert_eq!(services(&pool, carol).await, Services::ALL);
    assert!(
        credits::unfunded_among(&pool, &[carol])
            .await
            .unwrap()
            .is_empty()
    );

    // The organization's bill turns overdue: its members' metered services close.
    let due = due + DAY;
    issued_bill(&pool, acme.holder_id, 800, due).await;
    let overdue = bills::mark_overdue(&pool, products, due, 10).await.unwrap();
    assert_eq!(overdue.len(), 1);
    assert_eq!(services(&pool, bob).await, of(&[Service::Direct]));
    assert_eq!(services(&pool, carol).await, of(&[Service::Direct]));
    let mut unfunded = credits::unfunded_among(&pool, &[bob, carol]).await.unwrap();
    unfunded.sort_unstable();
    assert_eq!(unfunded, [bob, carol]);

    // It stops paying its members' usage; Bob pays his with credits of his own, which the
    // organization's overdue bill does not close.
    credits::set_postpaid(
        &pool,
        acme.holder_id,
        "metered",
        false,
        None,
        Actor::Admin.into(),
        due + 60,
    )
    .await
    .unwrap()
    .unwrap();
    credits::adjust(
        &pool,
        bob,
        "metered",
        1000,
        None,
        Actor::Admin.into(),
        due + 120,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(services(&pool, bob).await, Services::ALL);
    assert_eq!(
        credits::unfunded_among(&pool, &[bob, carol]).await.unwrap(),
        [carol]
    );
}

/// The pending events of `user_id` as (kind, reason), oldest first.
async fn events_of(pool: &Pool, user_id: i64) -> Vec<(String, String)> {
    events::list(pool, false, 1000)
        .await
        .unwrap()
        .into_iter()
        .filter(|queued| queued.user_id == user_id && queued.product == "team")
        .map(|queued| {
            let reason = match queued.event {
                Some(
                    Event::MemberJoined { reason, .. }
                    | Event::MemberLeft { reason, .. }
                    | Event::SeatAssigned { reason, .. }
                    | Event::SeatRemoved { reason, .. },
                ) => reason,
                _ => String::new(),
            };
            (queued.kind, reason)
        })
        .collect()
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(kind, reason)| ((*kind).to_owned(), (*reason).to_owned()))
        .collect()
}

/// The history of `user_id`'s seats as (tier, ended, reason), the earliest first.
async fn history(pool: &Pool, user_id: i64) -> Vec<(String, Option<i64>, Option<SeatEnd>)> {
    let mut periods = organizations::seat_history_of(pool, user_id, 100)
        .await
        .unwrap();
    periods.reverse();
    periods
        .into_iter()
        .map(|period| {
            (
                period.tier,
                period.ended.map(|(at, _)| at),
                period.ended.map(|(_, end)| end),
            )
        })
        .collect()
}

#[tokio::test]
async fn seats_keep_their_history_and_tell_their_plugins() {
    let (_dir, pool) = fixture().await;
    events::set_listeners(&pool, &["team".to_owned()], NOW)
        .await
        .unwrap();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let carol = user(&pool, "carol").await;
    let dave = user(&pool, "dave").await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    // Before the organization holds the product, nobody hears of its members.
    join(&pool, acme.id, bob, NOW).await;
    assert!(events_of(&pool, bob).await.is_empty());
    grant(&pool, &TEAM, acme.holder_id, "team", "team-month").await;
    join(&pool, acme.id, carol, NOW).await;
    assert_eq!(
        events_of(&pool, carol).await,
        pairs(&[("member.joined", "invited")])
    );
    for (member, at) in [(bob, NOW), (carol, NOW + 1)] {
        organizations::assign(&pool, &TEAM, acme.id, "team", member, &by(), at)
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(history(&pool, bob).await, [("team".to_owned(), None, None)]);

    // Taken back: the period ends, the plugin hears it, the member is to be told.
    let taken = NOW + HOUR;
    assert!(
        organizations::unassign(&pool, acme.id, "team", bob, &by(), taken)
            .await
            .unwrap()
    );
    assert_eq!(
        history(&pool, bob).await,
        [("team".to_owned(), Some(taken), Some(SeatEnd::TakenBack))]
    );
    assert_eq!(
        events_of(&pool, bob).await,
        pairs(&[
            ("seat.assigned", "assigned"),
            ("seat.removed", "taken_back")
        ])
    );
    let notices = organizations::seat_notices(&pool, taken, 100)
        .await
        .unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        (
            notices[0].period.user_id,
            notices[0].end,
            notices[0].period.org_name.as_str()
        ),
        (bob, SeatEnd::TakenBack, "Acme")
    );
    organizations::seat_noticed(&pool, notices[0].period.id)
        .await
        .unwrap();
    assert!(
        organizations::seat_notices(&pool, taken, 100)
            .await
            .unwrap()
            .is_empty()
    );

    // A renamed organization's open periods take its new name.
    organizations::rename(&pool, acme.id, "Acme Ltd", &by(), taken)
        .await
        .unwrap()
        .unwrap();
    let open = organizations::seat_history(&pool, acme.id, 10)
        .await
        .unwrap();
    assert_eq!(
        open.iter()
            .map(|period| (period.username.as_str(), period.org_name.as_str()))
            .collect::<Vec<_>>(),
        [("carol", "Acme Ltd"), ("bob", "Acme")]
    );

    // The entitlement ends: the seat stays assigned, its period ends when the time paid did,
    // and starts again when it is renewed.
    let lapsed = add_months(NOW, 1);
    let followed = organizations::follow(&pool, &TEAM, lapsed + 60)
        .await
        .unwrap();
    assert_eq!((followed.lapsed, followed.renewed), (1, 0));
    assert_eq!(
        organizations::follow(&pool, &TEAM, lapsed + 90)
            .await
            .unwrap(),
        Followed::default()
    );
    assert_eq!(
        history(&pool, carol).await,
        [("team".to_owned(), Some(lapsed), Some(SeatEnd::Lapsed))]
    );
    let (product, plan) = TEAM.plan("team", "business-month").unwrap();
    let renewed = lapsed + DAY;
    entitlements::grant(
        &pool,
        &TEAM,
        acme.holder_id,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        renewed,
    )
    .await
    .unwrap();
    let followed = organizations::follow(&pool, &TEAM, renewed).await.unwrap();
    assert_eq!((followed.lapsed, followed.renewed), (0, 1));
    assert_eq!(
        history(&pool, carol).await,
        [
            ("team".to_owned(), Some(lapsed), Some(SeatEnd::Lapsed)),
            ("business".to_owned(), None, None),
        ]
    );
    assert_eq!(
        events_of(&pool, carol).await,
        pairs(&[
            ("member.joined", "invited"),
            ("seat.assigned", "assigned"),
            ("seat.removed", "lapsed"),
            ("seat.assigned", "renewed"),
        ])
    );

    // Removed from the organization, a member loses its seats and is told; one that leaves
    // is not told.
    join(&pool, acme.id, dave, renewed).await;
    organizations::assign(&pool, &TEAM, acme.id, "team", dave, &by(), renewed)
        .await
        .unwrap()
        .unwrap();
    organizations::leave(&pool, acme.id, carol, &by(), true, renewed + 1)
        .await
        .unwrap()
        .unwrap();
    organizations::leave(&pool, acme.id, dave, &by(), false, renewed + 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        events_of(&pool, carol).await[4..],
        pairs(&[("seat.removed", "removed"), ("member.left", "removed")])
    );
    assert_eq!(
        events_of(&pool, dave).await,
        pairs(&[
            ("member.joined", "invited"),
            ("seat.assigned", "assigned"),
            ("seat.removed", "left"),
            ("member.left", "left"),
        ])
    );
    let told: Vec<(i64, SeatEnd)> = organizations::seat_notices(&pool, renewed + 2, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|notice| (notice.period.user_id, notice.end))
        .collect();
    // Carol's lapse, then her removal; dave left of his own accord.
    assert_eq!(told, [(carol, SeatEnd::Lapsed), (carol, SeatEnd::Removed)]);
    // A week later what was not told is dropped.
    assert!(
        organizations::seat_notices(&pool, renewed + 8 * DAY, 100)
            .await
            .unwrap()
            .is_empty()
    );

    // Dissolved: every seat ends and every member leaves, the payer included.
    organizations::assign(&pool, &TEAM, acme.id, "team", alice, &by(), renewed + 3)
        .await
        .unwrap()
        .unwrap();
    organizations::dissolve(&pool, acme.id, &by(), renewed + 4)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        events_of(&pool, alice).await,
        pairs(&[
            ("seat.assigned", "assigned"),
            ("seat.removed", "dissolved"),
            ("member.left", "dissolved"),
        ])
    );
    assert_eq!(
        events_of(&pool, bob).await[2..],
        pairs(&[("member.left", "dissolved")])
    );
    // The history outlives the organization.
    assert_eq!(
        organizations::seat_history(&pool, acme.id, 10)
            .await
            .unwrap()
            .len(),
        5
    );
}

#[tokio::test]
async fn seat_services_lapse_into_a_grace_period() {
    let (_dir, pool) = fixture().await;
    let products = Arc::new(team(3));
    let quotas = Quotas::new(
        pool.clone(),
        Arc::clone(&products),
        QuotaConfig {
            default: None,
            grace_days: 365,
        },
    );
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    join(&pool, acme.id, bob, NOW).await;
    grant(&pool, &products, acme.holder_id, "team", "team-month").await;
    organizations::assign(&pool, &products, acme.id, "team", bob, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    // Bob stores a file through the seat's services.
    let store = MetaStore::new(pool.clone());
    let root = DiskStat {
        is_dir: true,
        mtime_ns: 1,
        size: 0,
    };
    store.adopt(bob, &[(RelPath::root(), root)]).await.unwrap();
    let file = DiskStat {
        is_dir: false,
        mtime_ns: 2,
        size: 10,
    };
    store
        .record_write(bob, &RelPath::parse("a").unwrap(), file, None)
        .await
        .unwrap();
    let review = |at: i64| {
        let quotas = quotas.clone();
        async move { quota::review(&quotas, at, 100).await.unwrap() }
    };
    let grace = |at: i64| {
        let quotas = quotas.clone();
        async move { quotas.status(bob, at).await.unwrap().grace }
    };
    assert_eq!(review(NOW + 1).await.started, 0);

    // Taken back: the files the seat's services kept wait for the grace period, told.
    let taken = NOW + HOUR;
    organizations::unassign(&pool, acme.id, "team", bob, &by(), taken)
        .await
        .unwrap();
    let reviewed = review(taken + 1).await;
    assert_eq!(reviewed.started, 1);
    assert_eq!(
        (
            reviewed.notices[0].user_id,
            reviewed.notices[0].grace.reason
        ),
        (bob, Reason::Service)
    );
    // A seat given back ends it.
    organizations::assign(&pool, &products, acme.id, "team", bob, &by(), taken + 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(review(taken + 3).await.cleared, 1);
    assert_eq!(grace(taken + 3).await, None);

    // Leaving starts it again; an admin's switch ends it.
    organizations::leave(&pool, acme.id, bob, &by(), false, taken + 4)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(review(taken + 5).await.started, 1);
    assert_eq!(
        grace(taken + 5).await.map(|g| g.reason),
        Some(Reason::Service)
    );
    let username = Username::new("bob").unwrap();
    users::set_services(&pool, &username, of(&[Service::Files]))
        .await
        .unwrap();
    assert_eq!(review(taken + 6).await.cleared, 1);
    users::set_services(&pool, &username, Services::NONE)
        .await
        .unwrap();
    assert_eq!(review(taken + 7).await.started, 1);

    // The account's own tier ends it too.
    grant(&pool, &products, bob, "team", "team-month").await;
    assert_eq!(review(taken + 8).await.cleared, 1);
}

/// Stores a file of 10 bytes for `user_id`, as the web files do.
async fn store_a_file(pool: &Pool, user_id: i64) {
    let store = MetaStore::new(pool.clone());
    let root = DiskStat {
        is_dir: true,
        mtime_ns: 1,
        size: 0,
    };
    store
        .adopt(user_id, &[(RelPath::root(), root)])
        .await
        .unwrap();
    let file = DiskStat {
        is_dir: false,
        mtime_ns: 2,
        size: 10,
    };
    store
        .record_write(user_id, &RelPath::parse("a").unwrap(), file, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn files_a_postpaid_organization_paid_for_lapse_into_a_grace_period() {
    let (_dir, pool) = fixture().await;
    let products = Arc::new(METERED.clone());
    metering::keep_services(&pool, &products).await.unwrap();
    let quotas = Quotas::new(
        pool.clone(),
        Arc::clone(&products),
        QuotaConfig {
            default: None,
            grace_days: 365,
        },
    );
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let carol = user(&pool, "carol").await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    join(&pool, acme.id, bob, NOW).await;
    join(&pool, acme.id, carol, NOW).await;
    credits::set_currency(
        &pool,
        acme.holder_id,
        "metered",
        "CNY",
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    credits::set_postpaid(
        &pool,
        acme.holder_id,
        "metered",
        true,
        None,
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    // Bob and Carol store files through the services the organization's metering opens.
    assert_eq!(services(&pool, bob).await, Services::ALL);
    store_a_file(&pool, bob).await;
    store_a_file(&pool, carol).await;
    let review = |at: i64| {
        let quotas = quotas.clone();
        async move { quota::review(&quotas, at, 100).await.unwrap() }
    };
    let grace = |user_id: i64, at: i64| {
        let quotas = quotas.clone();
        async move {
            quotas
                .status(user_id, at)
                .await
                .unwrap()
                .grace
                .map(|grace| grace.reason)
        }
    };
    assert_eq!(review(NOW + 1).await.started, 0);

    // Bob leaves: his files wait for the grace period.
    let left = NOW + HOUR;
    organizations::leave(&pool, acme.id, bob, &by(), false, left)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(services(&pool, bob).await, Services::NONE);
    assert_eq!(review(left + 1).await.started, 1);
    assert_eq!(grace(bob, left + 1).await, Some(Reason::Service));
    assert_eq!(grace(carol, left + 1).await, None);

    // The organization no longer pays its members' metered usage: Carol's wait too.
    let stopped = left + HOUR;
    credits::set_postpaid(
        &pool,
        acme.holder_id,
        "metered",
        false,
        None,
        Actor::Admin.into(),
        stopped,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(review(stopped + 1).await.started, 1);
    assert_eq!(grace(carol, stopped + 1).await, Some(Reason::Service));

    // Bob's own postpaid account opens the services again: his grace ends.
    credits::set_currency(&pool, bob, "metered", "CNY", Actor::Admin.into(), stopped)
        .await
        .unwrap()
        .unwrap();
    credits::set_postpaid(
        &pool,
        bob,
        "metered",
        true,
        None,
        Actor::Admin.into(),
        stopped + 2,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(review(stopped + 3).await.cleared, 1);
    assert_eq!(grace(bob, stopped + 3).await, None);
}

#[tokio::test]
async fn dissolving_a_postpaid_organization_starts_its_members_grace() {
    let (_dir, pool) = fixture().await;
    let products = Arc::new(METERED.clone());
    metering::keep_services(&pool, &products).await.unwrap();
    let quotas = Quotas::new(
        pool.clone(),
        Arc::clone(&products),
        QuotaConfig {
            default: None,
            grace_days: 365,
        },
    );
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let acme = organizations::create(&pool, "Acme", alice, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    join(&pool, acme.id, bob, NOW).await;
    credits::set_currency(
        &pool,
        acme.holder_id,
        "metered",
        "CNY",
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    credits::set_postpaid(
        &pool,
        acme.holder_id,
        "metered",
        true,
        None,
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    store_a_file(&pool, bob).await;
    let at = NOW + HOUR;
    organizations::dissolve(&pool, acme.id, &by(), at)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(services(&pool, bob).await, Services::NONE);
    let reviewed = quota::review(&quotas, at + 1, 100).await.unwrap();
    assert!(
        reviewed
            .notices
            .iter()
            .any(|notice| notice.user_id == bob && notice.grace.reason == Reason::Service),
        "{reviewed:?}"
    );
}

#[test]
fn the_team_seats_template_is_valid() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../templates/team-seats/gono-cloud.toml");
    let text = std::fs::read_to_string(path).unwrap();
    let products = format!(
        "[products.{}",
        text.split_once("\n[products.")
            .unwrap()
            .1
            .split("\n[pages]")
            .next()
            .unwrap()
    );
    let registry = Products::from_toml(&products).unwrap();
    let product = registry.find("my-team").unwrap();
    assert!(product.organizations);
    assert!(product.sale.is_some());
}
