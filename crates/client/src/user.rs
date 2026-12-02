use super::{Client, Status};
use anyhow::Result;
use futures::{StreamExt, channel::mpsc};
use gpui::{Context, EventEmitter, SharedString, SharedUri, Task};
use postage::{sink::Sink, watch};
use std::sync::{Arc, Weak};
use util::ResultExt;

pub type LegacyUserId = u64;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Clone, Copy)]
pub struct ProjectId(pub u64);

impl ProjectId {
    pub fn to_proto(self) -> u64 {
        self.0
    }
}

#[derive(Default, Debug)]
pub struct User {
    pub legacy_id: LegacyUserId,
    pub username: SharedString,
    pub avatar_uri: SharedUri,
    pub name: Option<String>,
}

impl PartialOrd for User {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for User {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.username.cmp(&other.username)
    }
}

impl PartialEq for User {
    fn eq(&self, other: &Self) -> bool {
        self.legacy_id == other.legacy_id && self.username == other.username
    }
}

impl Eq for User {}

pub struct UserStore {
    current_user: watch::Receiver<Option<Arc<User>>>,
    client: Weak<Client>,
    _maintain_current_user: Task<Result<()>>,
    _handle_sign_out: Task<()>,
}

pub enum Event {
    PrivateUserInfoUpdated,
}

impl EventEmitter<Event> for UserStore {}

impl UserStore {
    pub fn new(client: Arc<Client>, cx: &Context<Self>) -> Self {
        let (mut current_user_tx, current_user_rx) = watch::channel();
        let (sign_out_tx, mut sign_out_rx) = mpsc::unbounded();

        client.sign_out_tx.lock().replace(sign_out_tx);

        Self {
            current_user: current_user_rx,
            client: Arc::downgrade(&client),
            _maintain_current_user: cx.spawn(async move |this, cx| {
                let mut status = client.status();
                let weak = Arc::downgrade(&client);
                drop(client);
                while let Some(status) = status.next().await {
                    // If the client is dropped, the app is shutting down.
                    let Some(client) = weak.upgrade() else {
                        return Ok(());
                    };
                    match status {
                        Status::SignedIn => {
                            if let Some(user_id) = client.user_id() {
                                let system_id = client.system_id().map(|id| id.to_string());
                                let response = client
                                    .cloud_client()
                                    .get_authenticated_user(system_id)
                                    .await
                                    .log_err();

                                let current_user = response.map(|response| {
                                    Arc::new(User {
                                        legacy_id: user_id,
                                        username: response.user.username.into(),
                                        avatar_uri: response.user.avatar_url.into(),
                                        name: response.user.name,
                                    })
                                });
                                let signed_in = current_user.is_some();
                                current_user_tx.send(current_user).await.ok();

                                this.update(cx, |_, cx| {
                                    if signed_in {
                                        cx.emit(Event::PrivateUserInfoUpdated);
                                    }
                                    cx.notify();
                                })?;
                            }
                        }
                        Status::SignedOut => {
                            current_user_tx.send(None).await.ok();
                            this.update(cx, |_, cx| {
                                cx.emit(Event::PrivateUserInfoUpdated);
                                cx.notify();
                            })?;
                        }
                        _ => {}
                    }
                }
                Ok(())
            }),
            _handle_sign_out: cx.spawn(async move |this, cx| {
                while let Some(()) = sign_out_rx.next().await {
                    let Some(client) = this
                        .read_with(cx, |this, _cx| this.client.upgrade())
                        .ok()
                        .flatten()
                    else {
                        break;
                    };

                    client.sign_out(cx).await;
                }
            }),
        }
    }

    pub fn current_user(&self) -> Option<Arc<User>> {
        self.current_user.borrow().clone()
    }

    pub fn watch_current_user(&self) -> watch::Receiver<Option<Arc<User>>> {
        self.current_user.clone()
    }
}
