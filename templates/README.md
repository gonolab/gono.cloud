# Templates

Starting points for integrators: a product plugin, a sample configuration and sample pages that
you copy, rename and fill in. Each is built and tested with the repository (the plugin's crate is
a workspace member, and `crates/server/plugins/tests` loads its component), so it keeps working
with the server of the same version.

| Template | What it sells |
| --- | --- |
| [subscription-licence](subscription-licence/) (T1) | An app's paid features for a period on a number of devices, checked offline with licence tokens. |

[docs/plugins.md](../docs/plugins.md) explains the plugins;
[docs/deployment.md](../docs/deployment.md) the configuration and the pages.
