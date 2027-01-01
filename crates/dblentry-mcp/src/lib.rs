mod skills;

use std::sync::Arc;

use dblentry_core::storage::StorageBackend;
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::*;
use rmcp::service::RequestContext;
use rmcp::{tool, tool_handler, tool_router, ErrorData, RoleServer, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;

fn schema_error(_: dblentry_core::StorageError) -> ErrorData {
    ErrorData::internal_error("Storage metadata query failed", None)
}

const FQL_REFERENCE: &str = include_str!("../../../docs/ai/fql-reference.md");

/// Result of executing a single FQL statement.
#[derive(Debug)]
pub struct FqlResult {
    pub output: String,
    pub journals_created: usize,
}

/// Trait for executing FQL queries. Implemented by the main dblentry crate
/// to avoid a cyclic dependency.
pub trait FqlEngine: Send + Sync {
    fn execute_fql(&self, fql: &str, entity: Option<&str>) -> Result<Vec<FqlResult>, String>;
}

#[derive(Clone)]
pub struct DblEntryMcp {
    engine: Arc<dyn FqlEngine>,
    storage: Arc<dyn StorageBackend>,
    tool_router: ToolRouter<Self>,
}

impl DblEntryMcp {
    pub fn new(engine: Arc<dyn FqlEngine>, storage: Arc<dyn StorageBackend>) -> Self {
        Self {
            engine,
            storage,
            tool_router: Self::tool_router(),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct ExecuteFqlInput {
    /// FQL statements to execute. Multiple statements can be separated by semicolons.
    fql: String,
    /// Optional entity to execute against (defaults to "default")
    #[serde(default)]
    entity: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct GetBalanceInput {
    /// Account ID (without the @ prefix)
    account: String,
    /// Date in YYYY-MM-DD format
    date: String,
    /// Optional entity (defaults to "default")
    #[serde(default)]
    entity: Option<String>,
    /// Optional dimension filter in format "Key=Value"
    #[serde(default)]
    dimension: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct GetStatementInput {
    /// Account ID (without the @ prefix)
    account: String,
    /// Start date in YYYY-MM-DD format
    from: String,
    /// End date in YYYY-MM-DD format
    to: String,
    /// Optional entity
    #[serde(default)]
    entity: Option<String>,
    /// Optional dimension filter "Key=Value"
    #[serde(default)]
    dimension: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct GetTrialBalanceInput {
    /// Date in YYYY-MM-DD format
    date: String,
    /// Optional entity
    #[serde(default)]
    entity: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct GetIncomeStatementInput {
    /// Start date in YYYY-MM-DD format
    from: String,
    /// End date in YYYY-MM-DD format
    to: String,
    /// Optional entity
    #[serde(default)]
    entity: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct GetSkillInput {
    /// Skill name, as returned by list_skills
    name: String,
}

#[derive(Deserialize, JsonSchema)]
struct EntityQuery {
    /// Entity ID to query
    entity: String,
}

/// Validate that a string is a safe date literal (YYYY-MM-DD format only).
fn is_safe_date(s: &str) -> bool {
    s.len() == 10
        && s.as_bytes()[4] == b'-'
        && s.as_bytes()[7] == b'-'
        && s.chars().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                c == '-'
            } else {
                c.is_ascii_digit()
            }
        })
}

/// Validate that a value contains only safe identifier characters.
fn is_safe_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

/// Validate that a dimension filter is in safe "Key=Value" format.
fn is_safe_dimension(s: &str) -> bool {
    if let Some(eq_pos) = s.find('=') {
        let key = &s[..eq_pos];
        let value = &s[eq_pos + 1..];
        !key.is_empty()
            && !value.is_empty()
            && key.chars().all(|c| c.is_alphanumeric() || c == '_')
            && value.chars().all(|c| {
                c.is_alphanumeric() || c == '_' || c == '/' || c == '-' || c == ' ' || c == '\''
            })
    } else {
        false
    }
}

impl DblEntryMcp {
    fn run_fql_sync(&self, fql: &str, entity: Option<&str>) -> Result<CallToolResult, ErrorData> {
        match self.engine.execute_fql(fql, entity) {
            Ok(results) => {
                let mut output = String::new();
                let mut total_journals = 0;
                for r in &results {
                    total_journals += r.journals_created;
                    if !r.output.trim().is_empty() {
                        output.push_str(&r.output);
                        output.push('\n');
                    }
                }
                if output.is_empty() {
                    output = format!(
                        "OK. {} statement(s) executed, {} journal(s) created.",
                        results.len(),
                        total_journals
                    );
                }
                Ok(CallToolResult::success(vec![Content::text(output)]))
            }
            Err(e) => Ok(CallToolResult::error(vec![Content::text(e)])),
        }
    }
}

#[tool_router]
impl DblEntryMcp {
    #[tool(
        description = "Execute one or more FQL (Financial Query Language) statements against the DblEntry ledger. Use this for creating accounts, recording journals, querying balances, and all other bookkeeping operations. Separate multiple statements with semicolons."
    )]
    fn execute_fql(
        &self,
        Parameters(input): Parameters<ExecuteFqlInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run_fql_sync(&input.fql, input.entity.as_deref())
    }

    #[tool(description = "Get the balance of an account at a specific date.")]
    fn get_balance(
        &self,
        Parameters(input): Parameters<GetBalanceInput>,
    ) -> Result<CallToolResult, ErrorData> {
        if !is_safe_identifier(&input.account) {
            return Ok(CallToolResult::error(vec![Content::text(
                "Invalid account ID",
            )]));
        }
        if !is_safe_date(&input.date) {
            return Ok(CallToolResult::error(vec![Content::text(
                "Invalid date format: expected YYYY-MM-DD",
            )]));
        }
        if let Some(ref d) = input.dimension {
            if !is_safe_dimension(d) {
                return Ok(CallToolResult::error(vec![Content::text(
                    "Invalid dimension format: expected Key=Value",
                )]));
            }
        }
        let dim = input
            .dimension
            .as_deref()
            .map(|d| format!(", {}", d))
            .unwrap_or_default();
        let fql = format!(
            "GET balance(@{}, {}{}) AS result",
            input.account, input.date, dim
        );
        self.run_fql_sync(&fql, input.entity.as_deref())
    }

    #[tool(description = "Get transaction statement for an account over a date range.")]
    fn get_statement(
        &self,
        Parameters(input): Parameters<GetStatementInput>,
    ) -> Result<CallToolResult, ErrorData> {
        if !is_safe_identifier(&input.account) {
            return Ok(CallToolResult::error(vec![Content::text(
                "Invalid account ID",
            )]));
        }
        if !is_safe_date(&input.from) || !is_safe_date(&input.to) {
            return Ok(CallToolResult::error(vec![Content::text(
                "Invalid date format: expected YYYY-MM-DD",
            )]));
        }
        if let Some(ref d) = input.dimension {
            if !is_safe_dimension(d) {
                return Ok(CallToolResult::error(vec![Content::text(
                    "Invalid dimension format: expected Key=Value",
                )]));
            }
        }
        let dim = input
            .dimension
            .as_deref()
            .map(|d| format!(", {}", d))
            .unwrap_or_default();
        let fql = format!(
            "GET statement(@{}, {}, {}{}) AS result",
            input.account, input.from, input.to, dim
        );
        self.run_fql_sync(&fql, input.entity.as_deref())
    }

    #[tool(description = "Get trial balance (all account balances) at a specific date.")]
    fn get_trial_balance(
        &self,
        Parameters(input): Parameters<GetTrialBalanceInput>,
    ) -> Result<CallToolResult, ErrorData> {
        if !is_safe_date(&input.date) {
            return Ok(CallToolResult::error(vec![Content::text(
                "Invalid date format: expected YYYY-MM-DD",
            )]));
        }
        let fql = format!("GET trial_balance({}) AS result", input.date);
        self.run_fql_sync(&fql, input.entity.as_deref())
    }

    #[tool(description = "Get income statement (revenue and expenses) for a date range.")]
    fn get_income_statement(
        &self,
        Parameters(input): Parameters<GetIncomeStatementInput>,
    ) -> Result<CallToolResult, ErrorData> {
        if !is_safe_date(&input.from) || !is_safe_date(&input.to) {
            return Ok(CallToolResult::error(vec![Content::text(
                "Invalid date format: expected YYYY-MM-DD",
            )]));
        }
        let fql = format!(
            "GET income_statement({}, {}) AS result",
            input.from, input.to
        );
        self.run_fql_sync(&fql, input.entity.as_deref())
    }

    #[tool(
        description = "Get the FQL language reference documentation. Use this to learn FQL syntax before writing queries."
    )]
    fn get_fql_spec(&self) -> String {
        FQL_REFERENCE.to_string()
    }

    #[tool(
        description = "List the available DblEntry agent skills (task-oriented guides). Start with dblentry-navigator."
    )]
    fn list_skills(&self) -> String {
        skills::all()
            .iter()
            .map(|s| format!("- {}: {}", s.name, s.description))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tool(description = "Get the full text of a DblEntry agent skill by name (see list_skills).")]
    fn get_skill(
        &self,
        Parameters(input): Parameters<GetSkillInput>,
    ) -> Result<CallToolResult, ErrorData> {
        match skills::find(&input.name) {
            Some(skill) => Ok(CallToolResult::success(vec![Content::text(skill.body)])),
            None => Ok(CallToolResult::error(vec![Content::text(format!(
                "Skill not found: {}. Use list_skills to see available skills.",
                input.name
            ))])),
        }
    }

    #[tool(description = "List all entities in the system.")]
    fn list_entities(&self) -> Result<String, ErrorData> {
        let entities: Vec<String> = self
            .storage
            .try_list_entities()
            .map_err(schema_error)?
            .iter()
            .map(|e| e.to_string())
            .collect();
        Ok(serde_json::to_string_pretty(&entities).unwrap())
    }

    #[tool(
        description = "Get schema information for an entity: its accounts (with types) and defined rates."
    )]
    fn get_schema(
        &self,
        Parameters(input): Parameters<EntityQuery>,
    ) -> Result<CallToolResult, ErrorData> {
        if !self
            .storage
            .try_entity_exists(&input.entity)
            .map_err(schema_error)?
        {
            return Ok(CallToolResult::error(vec![Content::text(format!(
                "Entity not found: {}",
                input.entity
            ))]));
        }
        let accounts: Vec<serde_json::Value> = self
            .storage
            .try_list_accounts(&input.entity)
            .map_err(schema_error)?
            .iter()
            .map(|(id, acct_type)| {
                let id_str = id.to_string();
                let rate = self
                    .storage
                    .try_get_unit_rate_id(&input.entity, &id_str)
                    .map_err(schema_error)?;
                Ok(serde_json::json!({
                    "id": id_str,
                    "type": format!("{:?}", acct_type).to_lowercase(),
                    "is_unit_account": rate.is_some(),
                    "unit_rate_id": rate.map(|r| r.to_string()),
                }))
            })
            .collect::<Result<_, ErrorData>>()?;
        let rates: Vec<String> = self
            .storage
            .try_list_rates(&input.entity)
            .map_err(schema_error)?
            .iter()
            .map(|r| r.to_string())
            .collect();
        let schema = serde_json::json!({
            "entity": input.entity,
            "accounts": accounts,
            "rates": rates,
        });
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&schema).unwrap(),
        )]))
    }
}

#[tool_handler]
impl ServerHandler for DblEntryMcp {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_prompts()
                .build(),
        )
        .with_instructions(
            "DblEntry is a Layer 2 database for double-entry bookkeeping. \
             Read the dblentry-navigator skill first (get_skill, the \
             dblentry://skills/dblentry-navigator resource, or the prompt of the same name), \
             and use the get_fql_spec tool to learn the FQL query language. \
             Then use execute_fql or the convenience tools to interact with the ledger.",
        )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let resources = skills::all()
            .iter()
            .map(|s| {
                RawResource::new(skills::uri(s.name), s.name)
                    .with_description(s.description)
                    .with_mime_type("text/markdown")
                    .no_annotation()
            })
            .collect();
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, ErrorData> {
        let skill = skills::name_from_uri(&request.uri)
            .and_then(skills::find)
            .ok_or_else(|| {
                ErrorData::resource_not_found(format!("Unknown resource: {}", request.uri), None)
            })?;
        Ok(ReadResourceResult::new(vec![ResourceContents::text(
            skill.body,
            request.uri,
        )
        .with_mime_type("text/markdown")]))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let prompts = skills::all()
            .iter()
            .map(|s| Prompt::new(s.name, Some(s.description), None))
            .collect();
        Ok(ListPromptsResult::with_all_items(prompts))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResult, ErrorData> {
        let skill = skills::find(&request.name).ok_or_else(|| {
            ErrorData::invalid_params(format!("Unknown prompt: {}", request.name), None)
        })?;
        Ok(GetPromptResult::new(vec![PromptMessage::new_text(
            PromptMessageRole::User,
            skill.body,
        )])
        .with_description(skill.description))
    }
}

/// Run DblEntry as an MCP server over stdio.
pub async fn run_mcp_stdio(
    engine: Arc<dyn FqlEngine>,
    storage: Arc<dyn StorageBackend>,
) -> Result<(), Box<dyn std::error::Error>> {
    let server = DblEntryMcp::new(engine, storage);
    let service = server.serve(rmcp::transport::io::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockEngine;

    impl FqlEngine for MockEngine {
        fn execute_fql(&self, fql: &str, _entity: Option<&str>) -> Result<Vec<FqlResult>, String> {
            if fql.contains("ERROR") {
                return Err("Test error".to_string());
            }
            Ok(vec![FqlResult {
                output: format!("Executed: {}", fql),
                journals_created: 1,
            }])
        }
    }

    #[test]
    fn test_fql_engine_success() {
        let engine = MockEngine;
        let result = engine.execute_fql("CREATE ACCOUNT @bank ASSET", None);
        assert!(result.is_ok());
        let results = result.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].journals_created, 1);
        assert!(results[0].output.contains("CREATE ACCOUNT"));
    }

    #[test]
    fn test_fql_engine_error() {
        let engine = MockEngine;
        let result = engine.execute_fql("ERROR", None);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "Test error");
    }

    #[test]
    fn test_fql_engine_with_entity() {
        let engine = MockEngine;
        let result = engine.execute_fql("GET balance(@bank, 2024-01-01) AS b", Some("corp"));
        assert!(result.is_ok());
    }

    #[test]
    fn test_fql_reference_included() {
        assert!(!FQL_REFERENCE.is_empty());
        assert!(FQL_REFERENCE.contains("CREATE ACCOUNT"));
    }

    #[test]
    fn test_fql_result_fields() {
        let result = FqlResult {
            output: "test output".to_string(),
            journals_created: 5,
        };
        assert_eq!(result.output, "test output");
        assert_eq!(result.journals_created, 5);
    }
}
