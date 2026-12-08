//! The bindings of both worlds, generated from `wit/`. The shared types are the crate's own
//! ([`crate::types`] and the like), so calls need no conversions.

wasmtime::component::bindgen!({
    path: "../../../wit",
    inline: "
        package gono:host;

        world plugins {
            include gono:commerce/product@1.0.0;
            include gono:commerce/payment@1.0.0;
        }
    ",
    world: "gono:host/plugins",
    imports: { default: async | trappable },
    exports: { default: async },
    with: {
        "gono:commerce/types": crate::types,
        "gono:commerce/product-types": crate::product_types,
        "gono:commerce/events": crate::events,
        "gono:commerce/payment-types": crate::payment_types,
    },
});
