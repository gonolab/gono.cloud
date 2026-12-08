# Templates

Starting points for integrators: a sample configuration, sample pages and, where the product
needs one, a product plugin, which you copy, rename and fill in. Each is tested with the
repository (a plugin's crate is a workspace member, `crates/server/plugins/tests` loads its
component, and the sample configurations are parsed by the server's tests), so it keeps working
with the server of the same version.

| Template | What it sells |
| --- | --- |
| [subscription-licence](subscription-licence/) (T1) | An app's paid features for a period on a number of devices, checked offline with licence tokens. |
| [perpetual-licence](perpetual-licence/) (T2) | An app's tier for good, with months of updates that holders renew; checked offline with licence tokens; no plugin. |
| [service-membership](service-membership/) (T3) | This server's own services (files, WebDAV, S3, relay) and storage while a membership runs; no plugin. |
| [storage-plans](storage-plans/) (T4) | Storage by size on top of a free quota, for the web files, WebDAV, the Nextcloud apps and S3; no plugin. |
| [metered-usage](metered-usage/) (T5) | Usage by the meter (relaying, downloads, storage, requests), paid from prepaid credits or on monthly bills; no plugin. |
| [team-seats](team-seats/) (T6) | An app's seats for a team: an organization's payer buys them and assigns them to its members, who get licences and services; no plugin. |

[docs/plugins.md](../docs/plugins.md) explains the plugins;
[docs/deployment.md](../docs/deployment.md) the configuration and the pages.
