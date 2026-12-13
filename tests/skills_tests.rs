use std::fs;
use std::sync::Arc;

use rmcp::model::{
    validate_skills, CacheScope, CallToolRequestParams, CallToolResult, ErrorCode,
    GetSkillRequestParams, ProtocolVersion, ReadResourceDirectoryRequestParams,
    ReadResourceRequestParams, ResourceContents, SkillResource, SkillResources,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, ServiceError};
use rmcp::ServiceExt;
use serde_json::json;

use syndicrate::clients::apple::ApplePodcastsClient;
use syndicrate::clients::feed::ReqwestFeedFetcher;
use syndicrate::clients::{FallbackPodcastDirectory, PodcastDirectory};
use syndicrate::config::Config;
use syndicrate::server::SyndicrateServer;
use syndicrate::service::SyndicrateService;
use syndicrate::skills::{SkillRegistry, SKILL_CACHE_TTL_MS};
use syndicrate::store::Store;
use syndicrate::telemetry::Telemetry;

fn build_test_service() -> SyndicrateService {
    let config = Config {
        enforce_ssrf_guard: true,
        user_agent: "syndicrate-skills-test/0.1".to_string(),
        ..Default::default()
    };
    let telemetry = Arc::new(Telemetry::new(false));
    let store = Store::open_in_memory().unwrap();
    let fetcher = Arc::new(
        ReqwestFeedFetcher::new(
            config.user_agent.clone(),
            config.http_timeout_secs,
            config.max_response_bytes,
            config.enforce_ssrf_guard,
        )
        .unwrap(),
    );
    let fallback: Arc<dyn PodcastDirectory> = Arc::new(
        ApplePodcastsClient::new(
            "http://127.0.0.1:1".to_string(),
            config.user_agent.clone(),
            config.http_timeout_secs,
        )
        .unwrap(),
    );
    let directory = Arc::new(FallbackPodcastDirectory::new(
        None,
        fallback,
        telemetry.clone(),
    ));
    SyndicrateService::new(config, store, fetcher, directory, telemetry)
}

#[tokio::test]
async fn mcp_skills_extension_end_to_end_with_builtin_skills() {
    let service = build_test_service();
    let server = SyndicrateServer::new(service);

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let client = ()
        .serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .unwrap();

    // 1. Capabilities declare SEP-2640 skills + directoryRead
    let peer_info = client.peer_info().expect("peer_info should be populated");
    assert!(peer_info.capabilities.supports_skills());
    assert!(peer_info.capabilities.supports_directory_read());

    // 2. skills/list returns all 4 built-in skills with valid manifests and caching hints
    let listed = client.list_skills(None).await.unwrap();
    assert_eq!(listed.skills.len(), 4);
    assert_eq!(listed.ttl_ms, Some(SKILL_CACHE_TTL_MS));
    assert_eq!(listed.cache_scope, Some(CacheScope::Public));
    validate_skills(&listed.skills).expect("listed skills must satisfy SEP-2640 validation");

    let expected_names: Vec<&str> = listed.skills.iter().map(|s| s.name()).collect();
    assert_eq!(
        expected_names,
        vec![
            "digest-creation",
            "full-text-search",
            "podcast-discovery",
            "rss-feed-management",
        ]
    );

    // 3. skills/get returns each skill directly; resources/read bytes match SHA-256 + size
    for expected_skill in &listed.skills {
        let got = client
            .get_skill(GetSkillRequestParams::new(&expected_skill.uri))
            .await
            .unwrap();
        assert_eq!(got.skill, *expected_skill);
        assert_eq!(got.ttl_ms, Some(SKILL_CACHE_TTL_MS));
        assert_eq!(got.cache_scope, Some(CacheScope::Public));

        let SkillResources::Files(entries) = &got.skill.resources else {
            panic!("expected static file manifest for {}", got.skill.uri);
        };
        assert!(!entries.is_empty());

        for entry in entries {
            let read = client
                .read_resource(ReadResourceRequestParams::new(&entry.uri))
                .await
                .unwrap();
            assert_eq!(read.contents.len(), 1);
            match &read.contents[0] {
                ResourceContents::TextResourceContents {
                    text, mime_type, ..
                } => {
                    assert_eq!(mime_type.as_deref(), Some("text/markdown"));
                    entry.verify(text.as_bytes()).expect(
                        "resources/read payload must verify against manifest digest & size",
                    );
                }
                other => panic!("expected text resource for {}, got {other:?}", entry.uri),
            }
        }
    }

    // 4. skills/get rejects unknown skill URIs with INVALID_PARAMS (-32602)
    let missing_skill_err = client
        .get_skill(GetSkillRequestParams::new("skill://nonexistent/SKILL.md"))
        .await
        .unwrap_err();
    match missing_skill_err {
        ServiceError::McpError(err) => assert_eq!(err.code, ErrorCode::INVALID_PARAMS),
        other => panic!("expected McpError INVALID_PARAMS, got {other:?}"),
    }

    // 5. resources/list includes all skill SKILL.md resources alongside rss:// resources
    let resources = client.list_all_resources().await.unwrap();
    let uris: Vec<&str> = resources.iter().map(|r| r.uri.as_str()).collect();
    assert!(uris.contains(&"rss://feeds"));
    assert!(uris.contains(&"rss://stats"));
    for skill in &listed.skills {
        assert!(
            uris.contains(&skill.uri.as_str()),
            "resources/list missing skill resource {}",
            skill.uri
        );
    }

    // 6. resources/directory/read works on skill directories and rejects non-directories
    let dir_res = client
        .read_resource_directory(ReadResourceDirectoryRequestParams::new(
            "skill://rss-feed-management",
        ))
        .await
        .unwrap();
    assert_eq!(dir_res.resources.len(), 1);
    assert_eq!(
        dir_res.resources[0].uri,
        "skill://rss-feed-management/SKILL.md"
    );

    let bad_dir_err = client
        .read_resource_directory(ReadResourceDirectoryRequestParams::new(
            "skill://rss-feed-management/SKILL.md",
        ))
        .await
        .unwrap_err();
    match bad_dir_err {
        ServiceError::McpError(err) => assert_eq!(err.code, ErrorCode::INVALID_PARAMS),
        other => panic!("expected McpError INVALID_PARAMS, got {other:?}"),
    }

    // 7. Path-traversal attempts via resources/read are strictly blocked
    // (on 2026-07-28+, rmcp translates RESOURCE_NOT_FOUND to INVALID_PARAMS per spec)
    for traversal_uri in [
        "skill://../../Cargo.toml",
        "skill://rss-feed-management/../../Cargo.toml",
        "skill://foo//etc/passwd",
        "skill://rss-feed-management/%2e%2e/Cargo.toml",
        "skill://rss-feed-management/missing.md",
    ] {
        let err = client
            .read_resource(ReadResourceRequestParams::new(traversal_uri))
            .await
            .unwrap_err();
        match err {
            ServiceError::McpError(mcp_err) => {
                assert_eq!(
                    mcp_err.code,
                    ErrorCode::INVALID_PARAMS,
                    "unexpected error code for '{traversal_uri}': {mcp_err:?}"
                );
            }
            other => {
                panic!("expected McpError INVALID_PARAMS for '{traversal_uri}', got {other:?}")
            }
        }
    }

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn mcp_skills_custom_directory_serves_nested_files_and_extra_frontmatter() {
    let tmp = tempfile::tempdir().unwrap();
    let skill_dir = tmp.path().join("custom-workflow");
    let refs_dir = skill_dir.join("references");
    fs::create_dir_all(&refs_dir).unwrap();

    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: custom-workflow\ndescription: Custom test workflow\nlicense: MIT\n---\n\n# Custom Workflow\n",
    )
    .unwrap();
    fs::write(refs_dir.join("checklist.md"), "# Checklist\n- Item 1\n").unwrap();

    let registry = Arc::new(SkillRegistry::from_dir(tmp.path()).unwrap());
    let server = SyndicrateServer::with_skills(build_test_service(), registry);

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let client = ().serve(client_io).await.unwrap();

    let listed = client.list_skills(None).await.unwrap();
    assert_eq!(listed.skills.len(), 1);
    let skill = &listed.skills[0];
    assert_eq!(skill.uri, "skill://custom-workflow/SKILL.md");
    assert_eq!(
        skill.frontmatter.extra.get("license"),
        Some(&serde_json::json!("MIT"))
    );

    let SkillResources::Files(entries) = &skill.resources else {
        panic!("expected static file manifest");
    };
    assert_eq!(entries.len(), 2);

    let dir_root = client
        .read_resource_directory(ReadResourceDirectoryRequestParams::new(
            "skill://custom-workflow",
        ))
        .await
        .unwrap();
    let dir_uris: Vec<&str> = dir_root.resources.iter().map(|r| r.uri.as_str()).collect();
    assert!(dir_uris.contains(&"skill://custom-workflow/SKILL.md"));
    assert!(dir_uris.contains(&"skill://custom-workflow/references"));

    let dir_refs = client
        .read_resource_directory(ReadResourceDirectoryRequestParams::new(
            "skill://custom-workflow/references",
        ))
        .await
        .unwrap();
    assert_eq!(dir_refs.resources.len(), 1);
    assert_eq!(
        dir_refs.resources[0].uri,
        "skill://custom-workflow/references/checklist.md"
    );

    let nested_read = client
        .read_resource(ReadResourceRequestParams::new(
            "skill://custom-workflow/references/checklist.md",
        ))
        .await
        .unwrap();
    match &nested_read.contents[0] {
        ResourceContents::TextResourceContents { text, .. } => {
            assert!(text.contains("- Item 1"));
        }
        other => panic!("expected text resource, got {other:?}"),
    }

    // Legacy Initialize peer retains RESOURCE_NOT_FOUND (-32002) for blocked/missing skill URIs
    let legacy_err = client
        .read_resource(ReadResourceRequestParams::new(
            "skill://custom-workflow/../../Cargo.toml",
        ))
        .await
        .unwrap_err();
    match legacy_err {
        ServiceError::McpError(mcp_err) => {
            assert_eq!(mcp_err.code, ErrorCode::RESOURCE_NOT_FOUND);
        }
        other => panic!("expected McpError RESOURCE_NOT_FOUND, got {other:?}"),
    }

    let _ = client.cancel().await;
    let _ = server_handle.await;
}

fn extract_tool_json(result: &CallToolResult) -> serde_json::Value {
    assert!(!result.is_error.unwrap_or(false));
    let first = serde_json::to_value(
        result
            .content
            .first()
            .expect("expected content block from tool call"),
    )
    .unwrap();
    let text = first["text"]
        .as_str()
        .expect("expected text content block from tool call");
    serde_json::from_str(text).expect("expected valid JSON tool output")
}

#[tokio::test]
async fn mcp_load_skill_tool_lists_loads_nested_and_blocks_traversal() {
    let service = build_test_service();
    let server = SyndicrateServer::new(service);

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let client = ().serve(client_io).await.unwrap();

    // 1. Verify load_skill is listed in tools/list with read-only, idempotent, closed-world annotations
    let tools = client.list_all_tools().await.unwrap();
    let load_tool = tools
        .iter()
        .find(|t| t.name.as_ref() == "load_skill")
        .expect("load_skill must appear in tools/list");
    let annotations = load_tool
        .annotations
        .as_ref()
        .expect("load_skill must have annotations");
    assert_eq!(annotations.read_only_hint, Some(true));
    assert_eq!(annotations.destructive_hint, Some(false));
    assert_eq!(annotations.idempotent_hint, Some(true));
    assert_eq!(annotations.open_world_hint, Some(false));
    let load_schema = load_tool
        .output_schema
        .as_ref()
        .expect("load_skill must have output_schema");
    assert_eq!(
        load_schema.get("type").and_then(|v| v.as_str()),
        Some("object")
    );

    // 2. Calling load_skill with no arguments lists all 4 built-in skills
    let listed_result = client
        .call_tool(CallToolRequestParams::new("load_skill"))
        .await
        .unwrap();
    let listed_json = extract_tool_json(&listed_result);
    assert_eq!(
        listed_result.structured_content.as_ref(),
        Some(&listed_json),
        "load_skill list structured_content must match text JSON"
    );
    assert_eq!(listed_json["count"], 4);
    let skills = listed_json["skills"].as_array().unwrap();
    let names: Vec<&str> = skills.iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec![
            "digest-creation",
            "full-text-search",
            "podcast-discovery",
            "rss-feed-management",
        ]
    );
    for skill in skills {
        assert!(skill["uri"].as_str().unwrap().starts_with("skill://"));
        assert!(!skill["description"].as_str().unwrap().is_empty());
        assert!(skill["resources"].is_array());
    }

    // 3. Loading by short name returns frontmatter, full Markdown content, and verified resource manifest
    let by_name_args = json!({ "skill": "podcast-discovery" })
        .as_object()
        .cloned()
        .unwrap();
    let by_name_result = client
        .call_tool(CallToolRequestParams::new("load_skill").with_arguments(by_name_args))
        .await
        .unwrap();
    let by_name = extract_tool_json(&by_name_result);
    assert_eq!(
        by_name_result.structured_content.as_ref(),
        Some(&by_name),
        "load_skill detail structured_content must match text JSON"
    );
    assert_eq!(by_name["name"], "podcast-discovery");
    assert_eq!(by_name["uri"], "skill://podcast-discovery/SKILL.md");
    assert_eq!(by_name["frontmatter"]["name"], "podcast-discovery");
    let content = by_name["content"].as_str().unwrap();
    assert!(content.contains("# Podcast Discovery"));
    let resources: Vec<SkillResource> =
        serde_json::from_value(by_name["resources"].clone()).unwrap();
    assert_eq!(resources.len(), 1);
    resources[0]
        .verify(content.as_bytes())
        .expect("returned content must match resource digest and size");

    // 4. Loading by full skill:// URI and by `uri` alias both work
    let by_uri_args = json!({ "skill": "skill://rss-feed-management/SKILL.md" })
        .as_object()
        .cloned()
        .unwrap();
    let by_uri = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("load_skill").with_arguments(by_uri_args))
            .await
            .unwrap(),
    );
    assert_eq!(by_uri["name"], "rss-feed-management");
    assert!(by_uri["content"]
        .as_str()
        .unwrap()
        .contains("# RSS Feed Management"));

    let alias_args = json!({ "uri": "digest-creation" })
        .as_object()
        .cloned()
        .unwrap();
    let by_alias = extract_tool_json(
        &client
            .call_tool(CallToolRequestParams::new("load_skill").with_arguments(alias_args))
            .await
            .unwrap(),
    );
    assert_eq!(by_alias["name"], "digest-creation");
    assert!(by_alias["content"]
        .as_str()
        .unwrap()
        .contains("# Digest Creation"));

    // 5. Unknown skill names and path-traversal attempts are rejected
    for bad in [
        "nonexistent",
        "../Cargo.toml",
        "skill://../../Cargo.toml",
        "skill://rss-feed-management/../../Cargo.toml",
    ] {
        let bad_args = json!({ "skill": bad }).as_object().cloned().unwrap();
        let err = client
            .call_tool(CallToolRequestParams::new("load_skill").with_arguments(bad_args))
            .await
            .unwrap_err();
        match err {
            ServiceError::McpError(mcp_err) => {
                assert_ne!(mcp_err.code, ErrorCode::INTERNAL_ERROR);
            }
            other => panic!("expected McpError for '{bad}', got {other:?}"),
        }
    }

    let _ = client.cancel().await;
    let _ = server_handle.await;

    // 6. Custom directory skills support extra frontmatter and nested resource URIs via load_skill
    let tmp = tempfile::tempdir().unwrap();
    let skill_dir = tmp.path().join("custom-workflow");
    let refs_dir = skill_dir.join("references");
    fs::create_dir_all(&refs_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: custom-workflow\ndescription: Custom test workflow\nlicense: MIT\n---\n\n# Custom Workflow\n",
    )
    .unwrap();
    fs::write(refs_dir.join("checklist.md"), "# Checklist\n- Item 1\n").unwrap();

    let registry = Arc::new(SkillRegistry::from_dir(tmp.path()).unwrap());
    let custom_server = SyndicrateServer::with_skills(build_test_service(), registry);

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let custom_handle = tokio::spawn(async move {
        let running = custom_server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let custom_client = ().serve(client_io).await.unwrap();

    let custom_args = json!({ "skill": "custom-workflow" })
        .as_object()
        .cloned()
        .unwrap();
    let custom_skill = extract_tool_json(
        &custom_client
            .call_tool(CallToolRequestParams::new("load_skill").with_arguments(custom_args))
            .await
            .unwrap(),
    );
    assert_eq!(custom_skill["frontmatter"]["license"], "MIT");
    assert!(custom_skill["content"]
        .as_str()
        .unwrap()
        .contains("# Custom Workflow"));
    assert_eq!(custom_skill["resources"].as_array().unwrap().len(), 2);

    let nested_args = json!({ "skill": "skill://custom-workflow/references/checklist.md" })
        .as_object()
        .cloned()
        .unwrap();
    let nested = extract_tool_json(
        &custom_client
            .call_tool(CallToolRequestParams::new("load_skill").with_arguments(nested_args))
            .await
            .unwrap(),
    );
    assert_eq!(
        nested["uri"],
        "skill://custom-workflow/references/checklist.md"
    );
    assert_eq!(nested["mime_type"], "text/markdown");
    assert!(nested["content"].as_str().unwrap().contains("- Item 1"));

    let _ = custom_client.cancel().await;
    let _ = custom_handle.await;
}
