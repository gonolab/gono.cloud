//! Sign-in codes (`gono_server_core::sign_in_codes`) and the sign-up with an email address on the
//! backend the environment chooses (`db::testing`): a right code names the account of the
//! address and records the sign-in, the binding to a browser, the tries, the limits, the
//! cleanup, and the rule of the last way in for addresses.

use std::sync::LazyLock;

use gono_server_core::{
    Username, audit,
    db::{self, Pool},
    email::{self, CODE_TTL_SECS, DAY_SECS, Key, MAX_ATTEMPTS, Removed, SEND_INTERVAL_SECS},
    sign_in_codes::{
        self, Binding, Channel, NewCode, Requester, SENDS_PER_ADDRESS, SENDS_PER_ADDRESS_AND_NET,
        SENDS_PER_NET, Used,
    },
    users::{self, CreatedVia, EmailSignedUp, NewUser},
};

/// A fixed "now" far from the real clock, so that the tests choose every time themselves.
const NOW: i64 = 1_800_000_000;

/// The server's key file.
static KEY: LazyLock<Key> = LazyLock::new(|| Key::from_bytes(&[7; 32]));

/// The owner's browser, which asks from 192.0.2.7.
static OWNER: LazyLock<Requester> = LazyLock::new(|| browser("owner cookie", "192.0.2.7"));

/// A browser at address `ip` with code cookie `cookie`.
fn browser(cookie: &str, ip: &str) -> Requester {
    Requester::new(&KEY, cookie, ip.parse().unwrap())
}

/// A database with alice, who has the address `alice@example.com` and a password.
async fn fixture() -> (tempfile::TempDir, Pool, i64) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let username = Username::new("alice").unwrap();
    let alice = users::create(
        &pool,
        &NewUser {
            username: &username,
            display_name: "Alice",
            password_hash: "hash",
            is_admin: false,
            services: gono_server_core::services::Services::NONE,
        },
        |_| Ok(()),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE users SET email = 'alice@example.com' WHERE id = ?")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    (dir, pool, alice)
}

/// A new code for `address` asked for by `requester`; panics on a refusal.
async fn sent(pool: &Pool, requester: &Requester, address: &str, now: i64) -> sign_in_codes::Code {
    match sign_in_codes::send_code(pool, &KEY, Channel::Email, address, requester, now)
        .await
        .unwrap()
    {
        NewCode::Code(code) => code,
        other => panic!("no code: {other:?}"),
    }
}

/// A try at the code of `address` from the browser of `binding`.
async fn try_code(pool: &Pool, binding: &Binding, address: &str, code: &str, now: i64) -> Used {
    sign_in_codes::use_code(
        pool,
        &KEY,
        Channel::Email,
        address,
        binding,
        code,
        Some("192.0.2.7".parse().unwrap()),
        now,
    )
    .await
    .unwrap()
}

/// A code that is not `code`.
fn other_than(code: &str) -> String {
    let value: u32 = code.parse().unwrap();
    format!("{:06}", (value + 1) % 1_000_000)
}

async fn records(pool: &Pool, user: i64) -> Vec<audit::Entry> {
    audit::list(pool, Some(user), None, 100).await.unwrap()
}

#[tokio::test]
async fn a_right_code_names_the_account_of_the_address_and_records_the_sign_in() {
    let (_dir, pool, alice) = fixture().await;
    let code = sent(&pool, &OWNER, "alice@example.com", NOW).await;
    assert_eq!(code.code.len(), 6);
    assert_eq!(code.expires_at, NOW + CODE_TTL_SECS);
    // The database holds a keyed digest, never the code.
    let stored: Vec<u8> = sqlx::query_scalar("SELECT code_hash FROM sign_in_codes WHERE id = ?")
        .bind(code.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored.len(), 32);
    assert!(!stored.windows(6).any(|w| w == code.code.as_bytes()));

    match try_code(
        &pool,
        &OWNER.binding,
        "alice@example.com",
        &code.code,
        NOW + 5,
    )
    .await
    {
        Used::Account(user) => assert_eq!(user.id, alice),
        other => panic!("{other:?}"),
    }
    let record = records(&pool, alice).await.remove(0);
    assert_eq!(record.kind, "signed_in");
    assert_eq!(record.client_ip.as_deref(), Some("192.0.2.7"));
    assert_eq!(record.details, r#"{"method":"email_code"}"#);
    assert!(!record.details.contains("example.com"));
    // A used code ends.
    assert_eq!(
        try_code(
            &pool,
            &OWNER.binding,
            "alice@example.com",
            &code.code,
            NOW + 6
        )
        .await,
        Used::Expired
    );
    // The account of an address is found by its stored form only.
    assert_eq!(
        sign_in_codes::account(&pool, Channel::Email, "alice@example.com")
            .await
            .unwrap()
            .map(|user| user.id),
        Some(alice)
    );
}

#[tokio::test]
async fn an_address_no_account_has_may_sign_up_and_a_disabled_account_is_named_unrecorded() {
    let (_dir, pool, alice) = fixture().await;
    let code = sent(&pool, &OWNER, "new@example.com", NOW).await;
    assert_eq!(
        try_code(
            &pool,
            &OWNER.binding,
            "new@example.com",
            &code.code,
            NOW + 1
        )
        .await,
        Used::NoAccount
    );

    users::set_enabled(&pool, &Username::new("alice").unwrap(), false)
        .await
        .unwrap();
    let before = records(&pool, alice).await.len();
    let code = sent(&pool, &OWNER, "alice@example.com", NOW).await;
    match try_code(
        &pool,
        &OWNER.binding,
        "alice@example.com",
        &code.code,
        NOW + 1,
    )
    .await
    {
        Used::Account(user) => assert!(!user.enabled),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        records(&pool, alice).await.len(),
        before,
        "no sign-in to record"
    );
}

#[tokio::test]
async fn a_code_is_tried_only_from_its_browser_and_a_few_times() {
    let (_dir, pool, _) = fixture().await;
    let address = "alice@example.com";
    let code = sent(&pool, &OWNER, address, NOW).await;
    // A stranger's browser reaches no code, and counts no try at the owner's.
    let stranger = browser("stranger cookie", "198.51.100.1");
    for _ in 0..MAX_ATTEMPTS + 2 {
        assert_eq!(
            try_code(&pool, &stranger.binding, address, &code.code, NOW + 1).await,
            Used::Expired
        );
    }
    // A stranger's own code for the address ends nothing of the owner's.
    sent(&pool, &stranger, address, NOW + 2).await;
    // Wrong tries count down; the last one ends the code.
    let wrong = other_than(&code.code);
    for left in (1..MAX_ATTEMPTS).rev() {
        assert_eq!(
            try_code(&pool, &OWNER.binding, address, &wrong, NOW + 3).await,
            Used::Wrong(left)
        );
    }
    assert_eq!(
        try_code(&pool, &OWNER.binding, address, &wrong, NOW + 3).await,
        Used::Wrong(0)
    );
    assert_eq!(
        try_code(&pool, &OWNER.binding, address, &code.code, NOW + 3).await,
        Used::Expired
    );

    // A new code of the same browser ends its earlier one; an expired code is gone.
    let first = sent(&pool, &OWNER, address, NOW + SEND_INTERVAL_SECS).await;
    let second = sent(&pool, &OWNER, address, NOW + 2 * SEND_INTERVAL_SECS).await;
    if first.code != second.code {
        assert_eq!(
            try_code(&pool, &OWNER.binding, address, &first.code, NOW + 130).await,
            Used::Wrong(MAX_ATTEMPTS - 1)
        );
    }
    let late = second.expires_at;
    assert_eq!(
        try_code(&pool, &OWNER.binding, address, &second.code, late).await,
        Used::Expired
    );
    // The code is checked on the address as stored: another address finds none.
    let third = sent(&pool, &OWNER, address, NOW + 3 * SEND_INTERVAL_SECS).await;
    assert_eq!(
        try_code(
            &pool,
            &OWNER.binding,
            "bob@example.com",
            &third.code,
            NOW + 190
        )
        .await,
        Used::Expired
    );
}

#[tokio::test]
async fn codes_are_limited_per_address_network_and_day() {
    let (_dir, pool, _) = fixture().await;
    let address = "alice@example.com";
    sent(&pool, &OWNER, address, NOW).await;
    match sign_in_codes::send_code(&pool, &KEY, Channel::Email, address, &OWNER, NOW + 10)
        .await
        .unwrap()
    {
        NewCode::TooSoon(wait) => assert_eq!(wait, SEND_INTERVAL_SECS - 10),
        other => panic!("{other:?}"),
    }
    // Another network may ask at once.
    let elsewhere = browser("elsewhere", "198.51.100.1");
    sent(&pool, &elsewhere, address, NOW + 10).await;

    // Per address and network.
    let mut at = NOW;
    for _ in 1..SENDS_PER_ADDRESS_AND_NET {
        at += SEND_INTERVAL_SECS;
        sent(&pool, &OWNER, address, at).await;
    }
    at += SEND_INTERVAL_SECS;
    assert!(matches!(
        sign_in_codes::send_code(&pool, &KEY, Channel::Email, address, &OWNER, at)
            .await
            .unwrap(),
        NewCode::DailyLimit
    ));
    // Per address, from every network: 5 from OWNER's, 1 from elsewhere so far.
    for n in 0..SENDS_PER_ADDRESS - SENDS_PER_ADDRESS_AND_NET - 1 {
        sent(&pool, &browser("b", &format!("10.{n}.0.1")), address, at).await;
        at += 1;
    }
    let far = browser("far", "2001:db8::1");
    assert!(matches!(
        sign_in_codes::send_code(&pool, &KEY, Channel::Email, address, &far, at)
            .await
            .unwrap(),
        NewCode::DailyLimit
    ));
    // A day later it starts again.
    sent(&pool, &far, address, at + DAY_SECS).await;

    // Per network, for every address.
    let network = browser("net", "192.0.2.200");
    let mut sent_from_net = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sign_in_codes WHERE client_net = '192.0.2.0/24' AND created_at > ?",
    )
    .bind(at - DAY_SECS)
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut n = 0;
    while sent_from_net < SENDS_PER_NET {
        sent(&pool, &network, &format!("user{n}@example.com"), at).await;
        sent_from_net += 1;
        n += 1;
    }
    assert!(matches!(
        sign_in_codes::send_code(
            &pool,
            &KEY,
            Channel::Email,
            "other@example.com",
            &network,
            at
        )
        .await
        .unwrap(),
        NewCode::DailyLimit
    ));
}

#[tokio::test]
async fn ended_codes_are_purged_a_day_after_they_were_made() {
    let (_dir, pool, _) = fixture().await;
    let used = sent(&pool, &OWNER, "alice@example.com", NOW).await;
    try_code(
        &pool,
        &OWNER.binding,
        "alice@example.com",
        &used.code,
        NOW + 1,
    )
    .await;
    let unsent = sent(&pool, &OWNER, "new@example.com", NOW + 100).await;
    sign_in_codes::discard(&pool, unsent.id, NOW + 101)
        .await
        .unwrap();
    assert_eq!(sign_in_codes::purge(&pool, NOW + 1000).await.unwrap(), 0);
    assert_eq!(
        sign_in_codes::purge(&pool, NOW + DAY_SECS).await.unwrap(),
        1
    );
    assert_eq!(
        sign_in_codes::purge(&pool, NOW + 100 + DAY_SECS)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn an_address_signs_up_once_within_the_caps() {
    let (_dir, pool, _) = fixture().await;
    let ip = Some("192.0.2.9".parse().unwrap());
    let name = Username::new("em12345678").unwrap();
    let user = match users::sign_up_with_email(
        &pool,
        "new@example.com",
        &name,
        "New",
        Some("v1"),
        ip,
        NOW,
        |_| Ok(()),
    )
    .await
    .unwrap()
    {
        EmailSignedUp::Created(user) => user,
        other => panic!("{other:?}"),
    };
    assert_eq!(user.created_via, CreatedVia::Email);
    assert!(user.enabled);
    assert_eq!(
        email::address(&pool, user.id).await.unwrap().as_deref(),
        Some("new@example.com")
    );
    let record = records(&pool, user.id).await.remove(0);
    assert_eq!(record.kind, "account.created");
    assert_eq!(record.client_ip.as_deref(), Some("192.0.2.9"));
    assert_eq!(record.details, r#"{"terms":"v1","via":"email"}"#);
    // Self-service: it may rename itself and delete itself.
    assert!(CreatedVia::Email.is_self_service());

    // The address is taken now; so is the username.
    let other = Username::new("em87654321").unwrap();
    assert_eq!(
        users::sign_up_with_email(
            &pool,
            "new@example.com",
            &other,
            "x",
            None,
            ip,
            NOW,
            |_| Ok(())
        )
        .await
        .unwrap(),
        EmailSignedUp::AddressTaken
    );
    assert_eq!(
        users::sign_up_with_email(&pool, "two@example.com", &name, "x", None, ip, NOW, |_| Ok(
            ()
        ))
        .await
        .unwrap(),
        EmailSignedUp::UsernameTaken
    );
    // The daily cap of the network counts every sign-up.
    for n in 1..users::SIGNUPS_PER_NET_PER_DAY {
        let name = Username::new(format!("emcap{n}")).unwrap();
        let address = format!("cap{n}@example.com");
        assert!(matches!(
            users::sign_up_with_email(&pool, &address, &name, "x", None, ip, NOW, |_| Ok(()))
                .await
                .unwrap(),
            EmailSignedUp::Created(_)
        ));
    }
    let late = Username::new("emlate").unwrap();
    assert_eq!(
        users::sign_up_with_email(
            &pool,
            "late@example.com",
            &late,
            "x",
            None,
            ip,
            NOW,
            |_| Ok(())
        )
        .await
        .unwrap(),
        EmailSignedUp::Limited
    );
}

#[tokio::test]
async fn the_address_of_an_account_without_a_password_is_its_last_way_in() {
    let (_dir, pool, alice) = fixture().await;
    let name = Username::new("emonly").unwrap();
    let EmailSignedUp::Created(user) = users::sign_up_with_email(
        &pool,
        "only@example.com",
        &name,
        "Only",
        None,
        None,
        NOW,
        |_| Ok(()),
    )
    .await
    .unwrap() else {
        panic!("not created");
    };
    assert_eq!(
        email::remove(&pool, user.id, None, NOW + 1).await.unwrap(),
        Removed::LastSignIn
    );
    assert_eq!(
        email::address(&pool, user.id).await.unwrap().as_deref(),
        Some("only@example.com")
    );
    // With a password it may go.
    assert_eq!(
        email::remove(&pool, alice, None, NOW + 1).await.unwrap(),
        Removed::Removed("alice@example.com".to_owned())
    );
}
