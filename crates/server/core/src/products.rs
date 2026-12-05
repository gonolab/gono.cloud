//! Products: what a device registers as (`devices.product`, protocol 4.1), and what its product's
//! class lets it do on the server.
//!
//! The table is code, not configuration: a product's class decides what its devices reach, so it
//! changes with a server release, never at an operator's whim. A slug the table does not know is
//! a remote-access product, as every product was before 3.1.0.
//!
//! - **Remote** products use the connect protocol: the control channel, the relay, `connect`,
//!   `lookup` and pairing. Each product has its own directory: a device sees, reaches and pairs
//!   with devices of its own product only, so that one product's device never lands in another
//!   product's trust list.
//! - **Licence-only** products register a device to an account to hold the product's licence.
//!   Registering needs no service of the account, and the device's credential reaches nothing
//!   but the account API: no control channel, no relay, no WebDAV, no OCS. Such devices are
//!   counted against a cap of their own, and removing one signs it out.

/// What a product's devices may do on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Remote access among the devices of the product (connect protocol). Registering needs the
    /// account's direct connection service, and two-step verification when the server requires
    /// it (`connect.require_two_factor`).
    Remote,
    /// A licence only: no connect protocol, no directory.
    LicenceOnly,
}

/// A product the server knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Product {
    /// The slug devices send.
    pub slug: &'static str,
    /// What its devices may do.
    pub class: Class,
    /// Its name for people.
    pub name: &'static str,
    /// Its name on pages in Chinese.
    pub name_zh: &'static str,
}

/// The products the server knows. Desk Show registered as `input-show` until 3.1.0, whose
/// migration 3 renamed those devices to `desk-show`; `input-show` is Input Show's own,
/// licence-only product since.
pub const PRODUCTS: &[Product] = &[
    Product {
        slug: "desk-show",
        class: Class::Remote,
        name: "Desk Show",
        name_zh: "方片远程",
    },
    Product {
        slug: "input-show",
        class: Class::LicenceOnly,
        name: "Input Show",
        name_zh: "Input Show",
    },
    Product {
        slug: "gono-md",
        class: Class::Remote,
        name: "gono.md",
        name_zh: "gono.md",
    },
];

/// The product of `slug`, if the server knows it.
pub fn find(slug: &str) -> Option<&'static Product> {
    PRODUCTS.iter().find(|product| product.slug == slug)
}

/// The class of the product `slug`: [`Class::Remote`] for a product the server does not know.
pub fn class(slug: &str) -> Class {
    find(slug).map_or(Class::Remote, |product| product.class)
}

/// Whether devices of the product `slug` use the connect protocol.
pub fn is_remote(slug: &str) -> bool {
    class(slug) == Class::Remote
}

/// The name of the product `slug` for people, in Chinese if `chinese`; the slug itself for a
/// product the server does not know.
pub fn name(slug: &str, chinese: bool) -> String {
    match find(slug) {
        Some(product) if chinese => product.name_zh.to_owned(),
        Some(product) => product.name.to_owned(),
        None => slug.to_owned(),
    }
}

/// The slugs of the licence-only products, for queries that leave their devices out.
pub fn licence_only() -> impl Iterator<Item = &'static str> {
    PRODUCTS
        .iter()
        .filter(|product| product.class == Class::LicenceOnly)
        .map(|product| product.slug)
}

/// The licence-only slugs as an SQL list, `('input-show')`, for `product NOT IN ...`. The slugs
/// are constants of `[a-z0-9-]`, so they need no quoting beyond the quotes.
pub fn licence_only_sql() -> String {
    let slugs: Vec<String> = licence_only().map(|slug| format!("'{slug}'")).collect();
    format!("({})", slugs.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn products_have_classes_and_names() {
        assert_eq!(class("desk-show"), Class::Remote);
        assert_eq!(class("input-show"), Class::LicenceOnly);
        assert_eq!(class("gono-md"), Class::Remote);
        // Unknown products keep remote access, as before 3.1.0.
        assert_eq!(class("something-else"), Class::Remote);
        assert_eq!(name("desk-show", false), "Desk Show");
        assert_eq!(name("desk-show", true), "方片远程");
        assert_eq!(name("something-else", true), "something-else");
        assert_eq!(licence_only().collect::<Vec<_>>(), ["input-show"]);
        assert_eq!(licence_only_sql(), "('input-show')");
        for (index, product) in PRODUCTS.iter().enumerate() {
            assert!(
                crate::devices::check_slug("product", product.slug).is_ok(),
                "{}",
                product.slug
            );
            assert!(
                PRODUCTS[..index]
                    .iter()
                    .all(|other| other.slug != product.slug),
                "{} twice",
                product.slug
            );
        }
    }
}
