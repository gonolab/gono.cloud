# Templates

Starting points for integrators: a sample configuration, sample pages and a sample product
plugin, which you copy, rename and fill in. The engine sells each from the configuration alone;
the plugin (`plugin/`) is optional and shows the hooks its case needs, each of its rules off until
a setting turns it on. Each template is tested with the repository (a plugin's crate is a
workspace member, `crates/server/plugins/tests` loads its component, and the sample
configurations are parsed by the server's tests), so it keeps working with the server of the
same version.

| Template | What it sells | What its plugin adds |
| --- | --- | --- |
| [subscription-licence](subscription-licence/) (T1) | An app's paid features for a period on a number of devices, checked offline with licence tokens. | Token fields by tier, a limit on paying ahead, a first-order bonus, a signed webhook of every event, a licence page and a status endpoint. |
| [perpetual-licence](perpetual-licence/) (T2) | An app's tier for good, with months of updates that holders renew; checked offline with licence tokens. | More months of updates for renewing on time and during a launch. |
| [service-membership](service-membership/) (T3) | This server's own services (files, WebDAV, S3, relay) and storage while a membership runs. | No membership bought or tried without an email address. |
| [storage-plans](storage-plans/) (T4) | Storage by size on top of a free quota, for the web files, WebDAV, the Nextcloud apps and S3. | A smaller plan only in the last days of a larger one. |
| [metered-usage](metered-usage/) (T5) | Usage by the meter (relaying, downloads, storage, requests), paid from prepaid credits or on monthly bills. | Signed alerts of low credits and of bills for the operator. |
| [team-seats](team-seats/) (T6) | An app's seats for a team: an organization's payer buys them and assigns them to its members, who get licences and services. | The organization in the tokens of members with a seat; a signed directory of members and seats. |

[docs/plugins.md](../docs/plugins.md) explains the plugins;
[docs/deployment.md](../docs/deployment.md) the configuration and the pages.
