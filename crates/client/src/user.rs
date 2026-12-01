use super::{Client, Status};
use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use cloud_api_client::{
    GetAuthenticatedUserResponse, KnownOrUnknown, Organization, OrganizationId, Plan, PlanInfo,
    UpdateSystemSettingsBody,
};
use cloud_api_types::OrganizationConfiguration;
use collections::HashMap;
use futures::{StreamExt, channel::mpsc};
use gpui::{AppContext as _, Context, EventEmitter, SharedString, SharedUri, Task};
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
    plan_info: Option<PlanInfo>,
    current_user: watch::Receiver<Option<Arc<User>>>,
    current_organization: Option<Arc<Organization>>,
    organizations: Vec<Arc<Organization>>,
    plans_by_organization: HashMap<OrganizationId, Plan>,
    configuration_by_organization: HashMap<OrganizationId, OrganizationConfiguration>,
    client: Weak<Client>,
    _maintain_current_user: Task<Result<()>>,
    _handle_sign_out: Task<()>,
}

pub enum Event {
    PrivateUserInfoUpdated,
    PlanUpdated,
    OrganizationChanged,
}

impl EventEmitter<Event> for UserStore {}

impl UserStore {
    pub fn new(client: Arc<Client>, cx: &Context<Self>) -> Self {
        let (mut current_user_tx, current_user_rx) = watch::channel();
        let (sign_out_tx, mut sign_out_rx) = mpsc::unbounded();

        client.sign_out_tx.lock().replace(sign_out_tx);

        Self {
            current_user: current_user_rx,
            current_organization: None,
            organizations: Vec::new(),
            plans_by_organization: HashMap::default(),
            configuration_by_organization: HashMap::default(),
            plan_info: None,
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

                                let current_user_and_response = if let Some(response) = response {
                                    let user = Arc::new(User {
                                        legacy_id: user_id,
                                        username: response.user.username.clone().into(),
                                        avatar_uri: response.user.avatar_url.clone().into(),
                                        name: response.user.name.clone(),
                                    });

                                    Some((user, response))
                                } else {
                                    None
                                };
                                current_user_tx
                                    .send(
                                        current_user_and_response
                                            .as_ref()
                                            .map(|(user, _)| user.clone()),
                                    )
                                    .await
                                    .ok();

                                cx.update(|cx| {
                                    if let Some((_, response)) = current_user_and_response {
                                        this.update(cx, |this, cx| {
                                            this.update_authenticated_user(response, cx)
                                        })
                                    } else {
                                        anyhow::Ok(())
                                    }
                                })?;

                                this.update(cx, |_, cx| cx.notify())?;
                            }
                        }
                        Status::SignedOut => {
                            current_user_tx.send(None).await.ok();
                            this.update(cx, |this, cx| {
                                this.clear_organizations();
                                this.clear_plan_and_usage();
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

    pub fn current_organization(&self) -> Option<Arc<Organization>> {
        self.current_organization.clone()
    }

    pub fn set_current_organization(
        &mut self,
        organization: Arc<Organization>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let is_same_organization = self
            .current_organization
            .as_ref()
            .is_some_and(|current| current.id == organization.id);

        if is_same_organization {
            return Task::ready(Ok(()));
        }

        let organization_id = organization.id.clone();
        self.current_organization.replace(organization);
        cx.emit(Event::OrganizationChanged);
        cx.notify();

        let Some(client) = self.client.upgrade() else {
            return Task::ready(Ok(()));
        };
        let Some(system_id) = client.system_id().map(|id| id.to_string()) else {
            // Without a system ID we have no addressable target row on the
            // server, so the selection stays purely session-local.
            return Task::ready(Ok(()));
        };
        let cloud_client = client.cloud_client();

        cx.background_spawn(async move {
            let body = UpdateSystemSettingsBody {
                selected_organization_id: Some(organization_id),
            };
            cloud_client
                .update_system_settings(system_id, body)
                .await
                .context("failed to persist selected organization")?;
            Ok(())
        })
    }

    pub fn organizations(&self) -> &Vec<Arc<Organization>> {
        &self.organizations
    }

    pub fn plan_for_organization(&self, organization_id: &OrganizationId) -> Option<Plan> {
        self.plans_by_organization.get(organization_id).copied()
    }

    pub fn current_organization_configuration(&self) -> Option<&OrganizationConfiguration> {
        let current_organization = self.current_organization.as_ref()?;

        self.configuration_by_organization
            .get(&current_organization.id)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_current_organization_configuration_for_test(
        &mut self,
        organization: Arc<Organization>,
        configuration: OrganizationConfiguration,
        cx: &mut Context<Self>,
    ) {
        self.current_organization = Some(organization.clone());
        self.organizations = vec![organization.clone()];
        self.configuration_by_organization
            .insert(organization.id.clone(), configuration);
        cx.emit(Event::OrganizationChanged);
        cx.notify();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_current_organization_plan_for_test(&mut self, plan: Plan, cx: &mut Context<Self>) {
        if let Some(organization) = &self.current_organization {
            self.plans_by_organization
                .insert(organization.id.clone(), plan);
        }
        cx.notify();
    }

    pub fn plan(&self) -> Option<Plan> {
        #[cfg(debug_assertions)]
        if let Ok(plan) = std::env::var("ZED_SIMULATE_PLAN").as_ref() {
            use cloud_api_client::Plan;

            return match plan.as_str() {
                "free" => Some(Plan::ZedFree),
                "trial" => Some(Plan::ZedProTrial),
                "pro" => Some(Plan::ZedPro),
                _ => {
                    panic!("ZED_SIMULATE_PLAN must be one of 'free', 'trial', or 'pro'");
                }
            };
        }

        if let Some(organization) = &self.current_organization {
            return self.plan_for_organization(&organization.id);
        }

        self.plan_info.as_ref().map(|info| info.plan())
    }

    pub fn current_organization_has_no_active_subscription(&self) -> bool {
        self.plan_info.is_some()
            && self
                .current_organization
                .as_ref()
                .is_some_and(|organization| {
                    !organization.is_personal
                        && !self.plans_by_organization.contains_key(&organization.id)
                })
    }

    pub fn subscription_period(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.plan_info
            .as_ref()
            .and_then(|plan| plan.subscription_period)
            .map(|subscription_period| {
                (
                    subscription_period.started_at.0,
                    subscription_period.ended_at.0,
                )
            })
    }

    pub fn trial_started_at(&self) -> Option<DateTime<Utc>> {
        self.plan_info
            .as_ref()
            .and_then(|plan| plan.trial_started_at)
            .map(|trial_started_at| trial_started_at.0)
    }

    /// Returns whether the user's account is too new to use the service.
    ///
    /// This only applies when operating under the user's personal organization,
    /// not a business organization.
    pub fn account_too_young(&self) -> bool {
        if let Some(org) = &self.current_organization {
            if !org.is_personal {
                return false;
            }
        }

        self.plan_info
            .as_ref()
            .map(|plan| plan.is_account_too_young)
            .unwrap_or_default()
    }

    /// Returns whether the current user has overdue invoices and usage should be blocked.
    pub fn has_overdue_invoices(&self) -> bool {
        self.plan_info
            .as_ref()
            .map(|plan| plan.has_overdue_invoices)
            .unwrap_or_default()
    }

    pub fn clear_organizations(&mut self) {
        self.organizations.clear();
        self.current_organization = None;
    }

    pub fn clear_plan_and_usage(&mut self) {
        self.plan_info = None;
    }

    fn update_authenticated_user(
        &mut self,
        response: GetAuthenticatedUserResponse,
        cx: &mut Context<Self>,
    ) {
        let previous_organization_id = self
            .current_organization
            .as_ref()
            .map(|organization| organization.id.clone());
        self.organizations = response.organizations.into_iter().map(Arc::new).collect();

        self.current_organization = response
            .default_organization_id
            .and_then(|default_organization_id| {
                self.organizations
                    .iter()
                    .find(|organization| organization.id == default_organization_id)
                    .cloned()
            })
            .or_else(|| self.organizations.first().cloned());
        self.plans_by_organization = response
            .plans_by_organization
            .into_iter()
            .map(|(organization_id, plan)| {
                let plan = match plan {
                    KnownOrUnknown::Known(plan) => plan,
                    KnownOrUnknown::Unknown(_) => {
                        // If we get a plan that we don't recognize, fall back to the Free plan.
                        Plan::ZedFree
                    }
                };

                (organization_id, plan)
            })
            .collect();
        self.configuration_by_organization =
            response.configuration_by_organization.into_iter().collect();

        self.plan_info = Some(response.plan);
        cx.emit(Event::PrivateUserInfoUpdated);
        // A reload replaces the selection when the user loses access to it, for example after
        // being removed from that organization. Listeners such as the LLM token must follow it.
        // The first load after sign-in is not a change, so it does not announce one.
        if previous_organization_id.is_some_and(|previous_organization_id| {
            self.current_organization
                .as_ref()
                .is_none_or(|organization| organization.id != previous_organization_id)
        }) {
            cx.emit(Event::OrganizationChanged);
        }
    }

    pub fn watch_current_user(&self) -> watch::Receiver<Option<Arc<User>>> {
        self.current_user.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test::make_get_authenticated_user_response;
    use gpui::TestAppContext;
    use http_client::FakeHttpClient;
    use settings::SettingsStore;
    use std::cell::Cell;
    use std::rc::Rc;

    #[gpui::test]
    async fn test_current_organization_has_no_active_subscription(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let client = cx.update(|cx| Client::new(FakeHttpClient::with_404_response(), cx));
        let user_store = cx.new(|cx| UserStore::new(client, cx));

        let organization = |id: &str, is_personal| Organization {
            id: OrganizationId(id.into()),
            name: id.into(),
            is_personal,
            ui_permissions: Default::default(),
        };

        assert!(!user_store.read_with(cx, |store, _| {
            store.current_organization_has_no_active_subscription()
        }));

        user_store.update(cx, |store, cx| {
            let mut response = make_get_authenticated_user_response(1, "user".into());
            response.organizations = vec![
                organization("personal", true),
                organization("unsubscribed", false),
                organization("paid", false),
            ];
            response.default_organization_id = Some(OrganizationId("unsubscribed".into()));
            response.plans_by_organization.insert(
                OrganizationId("personal".into()),
                KnownOrUnknown::Known(Plan::ZedPro),
            );
            response.plans_by_organization.insert(
                OrganizationId("paid".into()),
                KnownOrUnknown::Known(Plan::ZedBusiness),
            );
            store.update_authenticated_user(response, cx);
        });
        assert!(user_store.read_with(cx, |store, _| {
            store.current_organization_has_no_active_subscription()
        }));

        for organization in [organization("personal", true), organization("paid", false)] {
            user_store
                .update(cx, |store, cx| {
                    store.set_current_organization(Arc::new(organization), cx)
                })
                .await
                .unwrap();
            assert!(!user_store.read_with(cx, |store, _| {
                store.current_organization_has_no_active_subscription()
            }));
        }
    }

    #[gpui::test]
    async fn test_reload_announces_a_changed_current_organization(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let client = cx.update(|cx| Client::new(FakeHttpClient::with_404_response(), cx));
        let user_store = cx.new(|cx| UserStore::new(client, cx));
        let organization_changes = Rc::new(Cell::new(0));
        let _subscription = cx.update(|cx| {
            let organization_changes = organization_changes.clone();
            cx.subscribe(&user_store, move |_, event, _| {
                if matches!(event, Event::OrganizationChanged) {
                    organization_changes.set(organization_changes.get() + 1);
                }
            })
        });
        let reload = |organization_ids: &[&str], default_id: &str, cx: &mut TestAppContext| {
            let mut response = make_get_authenticated_user_response(1, "user".into());
            response.organizations = organization_ids
                .iter()
                .map(|id| Organization {
                    id: OrganizationId((*id).into()),
                    name: (*id).into(),
                    is_personal: *id == "personal",
                    ui_permissions: Default::default(),
                })
                .collect();
            response.default_organization_id = Some(OrganizationId(default_id.into()));
            user_store.update(cx, |store, cx| {
                store.update_authenticated_user(response, cx)
            });
        };

        reload(&["personal", "team"], "team", cx);
        organization_changes.set(0);

        reload(&["personal", "team"], "team", cx);
        assert_eq!(organization_changes.get(), 0);

        // Removed from the selected organization.
        reload(&["personal"], "personal", cx);
        assert_eq!(organization_changes.get(), 1);
        assert_eq!(
            user_store.read_with(cx, |store, _| store
                .current_organization()
                .map(|organization| organization.id.clone())),
            Some(OrganizationId("personal".into()))
        );
    }
}
