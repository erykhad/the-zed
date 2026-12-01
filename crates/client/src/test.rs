use std::collections::BTreeMap;

use cloud_api_client::{
    AuthenticatedUser, GetAuthenticatedUserResponse, KnownOrUnknown, Plan, PlanInfo,
};
use cloud_llm_client::{CurrentUsage, UsageData, UsageLimit};
use http_client::{AsyncBody, Request, http};

use crate::Credentials;

pub fn parse_authorization_header(req: &Request<AsyncBody>) -> Option<Credentials> {
    let mut auth_header = req
        .headers()
        .get(http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_whitespace();
    let user_id = auth_header.next()?.parse().ok()?;
    let access_token = auth_header.next()?;
    Some(Credentials {
        user_id,
        access_token: access_token.to_string(),
    })
}

pub fn make_get_authenticated_user_response(
    user_id: i32,
    username: String,
) -> GetAuthenticatedUserResponse {
    GetAuthenticatedUserResponse {
        user: AuthenticatedUser {
            id_v2: format!("user_{user_id}"),
            legacy_user_id: user_id,
            metrics_id: format!("metrics-id-{user_id}"),
            username: username.clone(),
            avatar_url: "".to_string(),
            github_login: username,
            name: None,
            accepted_tos_at: None,
            has_connected_to_collab_once: false,
        },
        organizations: vec![],
        default_organization_id: None,
        plans_by_organization: BTreeMap::new(),
        configuration_by_organization: BTreeMap::new(),
        plan: PlanInfo {
            plan: KnownOrUnknown::Known(Plan::ZedPro),
            subscription_period: None,
            usage: CurrentUsage {
                edit_predictions: UsageData {
                    used: 250,
                    limit: UsageLimit::Unlimited,
                },
            },
            trial_started_at: None,
            is_account_too_young: false,
            has_overdue_invoices: false,
        },
    }
}
