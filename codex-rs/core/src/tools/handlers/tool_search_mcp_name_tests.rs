//! Exact names distinguish tools whose legacy flattened identifiers collide.

use super::*;
use crate::tools::handlers::McpHandler;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn advertised_mcp_names_disambiguate_legacy_flattened_collisions() {
    let entries = [("ab", "c"), ("a", "bc")]
        .into_iter()
        .map(|(server, name)| {
            let mut info = tests::tool_info(server, name, "Shared");
            info.namespace_description = Some("Custom provider".to_string());
            McpHandler::new(info)
                .expect("MCP tool should build")
                .search_info()
                .expect("MCP search metadata")
        })
        .collect::<Vec<_>>();
    let expected = entries
        .iter()
        .map(|info| info.entry.to_loadable_spec())
        .collect::<Vec<_>>();
    let handler = ToolSearchHandler::new(entries, ToolSearchSourceListing::Include);
    assert_eq!(
        handler
            .search("mcp__ab__c", /*limit*/ 1, |_| true)
            .await
            .unwrap(),
        vec![expected[0].clone()]
    );
    assert_eq!(
        handler
            .search("mcp__a__bc", /*limit*/ 1, |_| true)
            .await
            .unwrap(),
        vec![expected[1].clone()]
    );
}
