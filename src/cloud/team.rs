//! Team Central read commands: organization status and cited org search.
//!
//! These commands are read-only and use `/v1/me/organizations` and
//! `/v1/orgs/:org/kb/search`. They never sync, promote, create, update, or
//! delete anything.

use std::collections::BTreeSet;

use noesora_engine::Store;
use serde_json::json;

use super::api::{self, CloudApi, OrganizationListItemV1, TeamSearchResponseV1};
use super::{auth, CloudError, CloudOutput};

pub(crate) fn status(store: &Store) -> Result<CloudOutput, CloudError> {
    let (account, token) = auth::authenticated_token(store)?;
    let api = CloudApi::new(&account.api_origin)?;
    status_with(&api, &token, &account)
}

pub(crate) fn status_with(
    api: &CloudApi,
    token: &str,
    account: &auth::CloudAccountV1,
) -> Result<CloudOutput, CloudError> {
    let organizations = fetch_organizations(api, token)?;
    let text = format_status_text(account, &organizations);
    Ok(CloudOutput::success(
        "team status",
        json!({
            "connected": true,
            "api_origin": &account.api_origin,
            "issuer": &account.issuer,
            "client_id": &account.client_id,
            "organizations": organizations,
        }),
        text,
    ))
}

pub(crate) fn search(
    store: &Store,
    query: &str,
    org: Option<&str>,
    mode: &str,
) -> Result<CloudOutput, CloudError> {
    validate_search(query, org, mode)?;
    let (account, token) = auth::authenticated_token(store)?;
    let api = CloudApi::new(&account.api_origin)?;
    search_with(&api, &token, query, org, mode)
}

pub(crate) fn search_with(
    api: &CloudApi,
    token: &str,
    query: &str,
    org: Option<&str>,
    mode: &str,
) -> Result<CloudOutput, CloudError> {
    validate_search(query, org, mode)?;
    let org_id = match org {
        Some(org) => org.to_owned(),
        None => resolve_organization(api, token)?,
    };
    let value = api.team_search(token, &org_id, query, mode)?;
    let response = api::parse_team_search_response(&value, &org_id, mode)?;
    let text = format_search_text(&response, &org_id);
    let payload = serde_json::to_value(&response).map_err(|_| {
        CloudError::new(
            "CLOUD_INTEGRITY",
            "Team Central search response could not be encoded.",
        )
    })?;
    Ok(CloudOutput::success("team search", payload, text))
}

fn validate_search(query: &str, org: Option<&str>, mode: &str) -> Result<(), CloudError> {
    if query.is_empty() {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Team Central search query must be non-empty.",
        ));
    }
    if !matches!(mode, "hybrid" | "text" | "semantic") {
        return Err(CloudError::new(
            "INVALID_ARGUMENT",
            "Team Central search mode must be hybrid, text, or semantic.",
        ));
    }
    if let Some(org) = org {
        api::validate_organization_id(org)?;
    }
    Ok(())
}

fn fetch_organizations(
    api: &CloudApi,
    token: &str,
) -> Result<Vec<OrganizationListItemV1>, CloudError> {
    let mut organizations = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut seen_offsets = BTreeSet::new();
    let mut offset = None;
    loop {
        let page = api.list_organizations(token, offset)?;
        for organization in page.organizations {
            if !seen_ids.insert(organization.id.clone()) {
                return Err(CloudError::new(
                    "CLOUD_INTEGRITY",
                    "Cloud organization list pagination repeated an organization.",
                ));
            }
            organizations.push(organization);
        }
        match page.next_offset {
            None => return Ok(organizations),
            Some(next) => {
                if offset == Some(next) || !seen_offsets.insert(next) {
                    return Err(CloudError::new(
                        "CLOUD_INTEGRITY",
                        "Cloud organization list pagination did not advance.",
                    ));
                }
                offset = Some(next);
            }
        }
    }
}

fn resolve_organization(api: &CloudApi, token: &str) -> Result<String, CloudError> {
    let organizations = fetch_organizations(api, token)?;
    match organizations.as_slice() {
        [] => Err(CloudError::new(
            "TEAM_ORGANIZATION_REQUIRED",
            "No team organization is available for this Cloud account. Join an organization to use Team Central.",
        )),
        [organization] => Ok(organization.id.clone()),
        many => {
            let ids = many
                .iter()
                .map(|organization| organization.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(CloudError::new(
                "TEAM_ORGANIZATION_AMBIGUOUS",
                format!(
                    "This Cloud account belongs to {} organizations. Pass --org <ORG_ID> to choose one: {ids}.",
                    many.len()
                ),
            ))
        }
    }
}

fn format_status_text(
    account: &auth::CloudAccountV1,
    organizations: &[OrganizationListItemV1],
) -> String {
    let mut lines = vec![
        format!("Cloud: connected to {}.", account.api_origin),
        format!("Issuer: {}", account.issuer),
        format!("Client: {}", account.client_id),
    ];
    if organizations.is_empty() {
        lines.push("Organizations: none".to_owned());
        return lines.join("\n");
    }
    lines.push(format!("Organizations: {}", organizations.len()));
    for organization in organizations {
        lines.push(format!(
            "  {} · {} · {} · {} · {} · {}",
            organization.id,
            organization.name,
            organization.status,
            organization.region,
            if organization.steward {
                "steward"
            } else {
                "member"
            },
            if organization.can_manage {
                "can manage"
            } else {
                "read-only"
            },
        ));
    }
    lines.join("\n")
}

fn format_search_text(response: &TeamSearchResponseV1, org_id: &str) -> String {
    if response.refused {
        return format!(
            "Refused: no evidence found ({})",
            response.reason.as_deref().unwrap_or("no_evidence")
        );
    }
    if response.hits.is_empty() {
        return "No evidence found.".to_owned();
    }
    response
        .hits
        .iter()
        .map(|hit| {
            format!(
                "{} [{}] · {}\nID: {}\nOrg: {}\nLocator: {}\nSpan: {}..{}\nHash: {}\nTrust tier: {}\n{}",
                hit.title,
                hit.scope,
                hit.doc_id,
                hit.doc_id,
                org_id,
                hit.locator,
                hit.span_start,
                hit.span_end,
                hit.doc_sha256,
                hit.trust_tier,
                hit.text,
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n---\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::test_support::{query_fields, TestReply, TestServer};
    use serde_json::{json, Value};

    fn organization(id: &str, name: &str) -> Value {
        json!({
            "id": id,
            "name": name,
            "status": "ready",
            "region": "us-central",
            "steward": false,
            "can_manage": true,
        })
    }

    fn search_response(org_id: &str, refused: bool) -> Value {
        if refused {
            json!({
                "schema": "noesora.team-kb.search/v1",
                "org_id": org_id,
                "mode": "hybrid",
                "hits": [],
                "refused": true,
                "reason": "no_evidence",
            })
        } else {
            json!({
                "schema": "noesora.team-kb.search/v1",
                "org_id": org_id,
                "mode": "hybrid",
                "hits": [{
                    "doc_id": "doc_00000000-0000-0000-0000-000000000001",
                    "org_id": org_id,
                    "title": "Team decision",
                    "scope": "central",
                    "trust_tier": "central-attested",
                    "locator": "kb/doc_00000000-0000-0000-0000-000000000001.md",
                    "span_start": 0,
                    "span_end": 13,
                    "doc_sha256": format!("sha256:{}", "a".repeat(64)),
                    "text": "Team decision",
                }],
                "refused": false,
                "reason": null,
            })
        }
    }

    #[test]
    fn status_with_reports_account_and_paginated_organizations() {
        let page_one = json!({
            "organizations": [
                organization("org_one", "One"),
                organization("org_two", "Two"),
            ],
            "next_offset": 2,
        });
        let page_two = json!({
            "organizations": [organization("org_three", "Three")],
            "next_offset": null,
        });
        let server = TestServer::start(vec![TestReply::json(page_one), TestReply::json(page_two)]);
        let api = CloudApi::new(&server.origin).expect("API client");
        let account = auth::test_account(&server.origin);

        let out = status_with(&api, "fixture-access-token", &account).expect("team status");
        assert_eq!(out.payload["ok"], true);
        assert_eq!(out.payload["command"], "team status");
        assert_eq!(out.payload["connected"], true);
        assert_eq!(out.payload["api_origin"], server.origin);
        assert_eq!(
            out.payload["organizations"].as_array().map(Vec::len),
            Some(3)
        );
        assert_eq!(out.payload["organizations"][2]["id"], "org_three");
        assert!(out.text.contains("Cloud: connected to "));
        assert!(out.text.contains("org_one · One · ready · us-central"));

        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/v1/me/organizations");
        assert_eq!(requests[1].path, "/v1/me/organizations?offset=2");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer fixture-access-token")
        );
    }

    #[test]
    fn search_with_resolves_single_org_and_formats_cited_hits() {
        let org_id = "org_one";
        let server = TestServer::start(vec![
            TestReply::json(json!({
                "organizations": [organization(org_id, "One")],
                "next_offset": null,
            })),
            TestReply::json(search_response(org_id, false)),
        ]);
        let api = CloudApi::new(&server.origin).expect("API client");

        let out = search_with(
            &api,
            "fixture-access-token",
            "team decision",
            None,
            "hybrid",
        )
        .expect("team search");
        assert_eq!(out.payload["ok"], true);
        assert_eq!(out.payload["command"], "team search");
        assert_eq!(out.payload["org_id"], org_id);
        assert_eq!(out.payload["refused"], false);
        assert_eq!(out.payload["hits"].as_array().map(Vec::len), Some(1));
        assert!(out.text.contains("Team decision [central]"));
        assert!(out
            .text
            .contains("Locator: kb/doc_00000000-0000-0000-0000-000000000001.md"));
        assert!(out.text.contains("Span: 0..13"));
        assert!(out
            .text
            .contains(&format!("Hash: sha256:{}", "a".repeat(64))));

        let requests = server.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/v1/me/organizations");
        let (path, query) = requests[1].path.split_once('?').expect("search query");
        assert_eq!(path, format!("/v1/orgs/{org_id}/kb/search"));
        let query = query_fields(&format!("?{query}"));
        assert_eq!(query["q"], "team decision");
        assert_eq!(query["mode"], "hybrid");
    }

    #[test]
    fn search_with_rejects_ambiguous_organizations_without_searching() {
        let server = TestServer::start(vec![TestReply::json(json!({
            "organizations": [
                organization("org_one", "One"),
                organization("org_two", "Two"),
            ],
            "next_offset": null,
        }))]);
        let api = CloudApi::new(&server.origin).expect("API client");

        let error = search_with(&api, "fixture-access-token", "needle", None, "text")
            .expect_err("ambiguous organization must fail");
        assert_eq!(error.code, "TEAM_ORGANIZATION_AMBIGUOUS");
        assert!(error.message.contains("--org"));
        assert!(error.message.contains("org_one"));
        assert!(error.message.contains("org_two"));

        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/v1/me/organizations");
    }

    #[test]
    fn search_with_uses_explicit_org_and_prints_refusal() {
        let org_id = "org_explicit";
        let server = TestServer::start(vec![TestReply::json(search_response(org_id, true))]);
        let api = CloudApi::new(&server.origin).expect("API client");

        let out = search_with(
            &api,
            "fixture-access-token",
            "missing evidence",
            Some(org_id),
            "hybrid",
        )
        .expect("team search refusal");
        assert_eq!(out.payload["ok"], true);
        assert_eq!(out.payload["refused"], true);
        assert_eq!(out.payload["reason"], "no_evidence");
        assert_eq!(out.text, "Refused: no evidence found (no_evidence)");

        let requests = server.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].path,
            format!("/v1/orgs/{org_id}/kb/search?q=missing+evidence&mode=hybrid")
        );
    }

    #[test]
    fn search_with_accepts_documented_cloud_kb_search_shape() {
        let org_id = "org_documented";
        let response = json!({
            "schema": "noesora.cloud-kb.search/v1",
            "mode": "text",
            "hits": [{
                "doc_id": "doc_00000000-0000-0000-0000-000000000002",
                "title": "Documented hit",
                "scope": "central",
                "trust_tier": "central-attested",
                "locator": "kb/doc_00000000-0000-0000-0000-000000000002.md",
                "span_start": 2,
                "span_end": 15,
                "doc_sha256": format!("sha256:{}", "b".repeat(64)),
                "text": "Documented hit",
            }],
            "refused": false,
            "reason": null,
        });
        let server = TestServer::start(vec![TestReply::json(response)]);
        let api = CloudApi::new(&server.origin).expect("API client");

        let out = search_with(
            &api,
            "fixture-access-token",
            "documented",
            Some(org_id),
            "text",
        )
        .expect("documented search shape");
        assert_eq!(out.payload["schema"], "noesora.cloud-kb.search/v1");
        assert!(out.payload.get("org_id").is_none());
        assert!(out.payload["hits"][0].get("org_id").is_none());
        assert!(out
            .text
            .contains("Locator: kb/doc_00000000-0000-0000-0000-000000000002.md"));
        assert!(out.text.contains("Span: 2..15"));
        assert_eq!(server.finish().len(), 1);
    }

    #[test]
    fn search_with_rejects_response_for_another_organization() {
        let server = TestServer::start(vec![TestReply::json(search_response("org_other", true))]);
        let api = CloudApi::new(&server.origin).expect("API client");

        let error = search_with(
            &api,
            "fixture-access-token",
            "needle",
            Some("org_mine"),
            "text",
        )
        .expect_err("cross-org response must fail");
        assert_eq!(error.code, "CLOUD_INTEGRITY");
        assert_eq!(server.finish().len(), 1);
    }
}
