//! The `wechat` import of payment plugins with `[payments.<id>] wechat = true` (the mini
//! program's virtual payment, D6): the mini program's access token, and signatures with the
//! session key of an account's latest sign-in in the mini program.
//!
//! The plugin host is made before the mini program and the sealing key are read, so `serve`
//! hands them to [`PluginWeChat`] afterwards ([`PluginWeChat::serve`]); until then, and on a
//! server without `[wechat]`, every call answers `not-allowed`. Session keys are kept, sealed
//! with `two_factor.key_file`, only while some payment plugin has `wechat = true`
//! ([`super::WeChat::keep_session_keys`]); a session opened by binding or signing up gets one
//! at the mini program's next sign-in.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use gono_server_core::{db::Pool, sealing::Purpose, two_factor, wechat as store};
use gono_server_plugins::{
    services::{WeChat as WeChatService, WeChatError},
    types::AccountId,
};
use secrecy::ExposeSecret as _;

use super::{WeChat, messages::SendError};

/// The `wechat` import's service, served once [`PluginWeChat::serve`] was called.
#[derive(Default)]
pub struct PluginWeChat {
    served: OnceLock<Served>,
}

struct Served {
    pool: Pool,
    wechat: Arc<WeChat>,
    key: Option<two_factor::Key>,
}

impl PluginWeChat {
    /// Serves the import with the mini program `wechat` and the sealing key `key` (without
    /// one, no session key is kept, and signing answers `no-session`).
    pub fn serve(&self, pool: Pool, wechat: Arc<WeChat>, key: Option<two_factor::Key>) {
        if let Some(key) = &key {
            wechat.keep_session_keys(key.clone());
        }
        let _ = self.served.set(Served { pool, wechat, key });
    }
}

#[async_trait]
impl WeChatService for PluginWeChat {
    async fn access_token(&self) -> anyhow::Result<Result<String, WeChatError>> {
        let Some(served) = self.served.get() else {
            return Ok(Err(WeChatError::NotAllowed));
        };
        let Some(tokens) = &served.wechat.tokens else {
            return Ok(Err(WeChatError::NotAllowed));
        };
        Ok(match tokens.current_token().await {
            Ok(token) => Ok(token.expose_secret().to_owned()),
            Err(SendError::Failed(why) | SendError::Refused(why)) => Err(WeChatError::Failed(why)),
            Err(SendError::NoSubscription) => {
                Err(WeChatError::Failed("no access token".to_owned()))
            }
        })
    }

    async fn sign_with_session_key(
        &self,
        account: AccountId,
        data: &[u8],
    ) -> anyhow::Result<Result<Vec<u8>, WeChatError>> {
        let Some(served) = self.served.get() else {
            return Ok(Err(WeChatError::NotAllowed));
        };
        let Some(key) = &served.key else {
            return Ok(Err(WeChatError::NoSession));
        };
        let now = gono_server_core::db::unix_now();
        let Some((session, sealed)) = store::session_key(&served.pool, account, now).await? else {
            return Ok(Err(WeChatError::NoSession));
        };
        let Some(session_key) = key.open(Purpose::WeChatSessionKey, session, &sealed) else {
            tracing::warn!(session, "a mini program's session key does not open");
            return Ok(Err(WeChatError::NoSession));
        };
        Ok(Ok(store::sign_with_session_key(&session_key, data)))
    }
}
