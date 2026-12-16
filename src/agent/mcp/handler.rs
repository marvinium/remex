#![expect(deprecated, reason = "refusing a deprecated capability requires naming its types")]

use rmcp::model::{
    ClientCapabilities, ClientInfo, CreateMessageRequestParams, CreateMessageResult,
    ElicitRequestParams, ElicitResult, ErrorCode, ErrorData, Implementation, ListRootsResult,
    ProtocolVersion,
};
use rmcp::service::{RequestContext, RoleClient};
use rmcp::ClientHandler;

const CLIENT_NAME: &str = "remex";

#[derive(Debug, Clone, Copy, Default)]
pub struct RemexClientHandler;

const NEGOTIATED_VERSION: ProtocolVersion = ProtocolVersion::V_2025_11_25;

impl RemexClientHandler {
    pub fn client_info() -> ClientInfo {
        ClientInfo::new(
            ClientCapabilities::default(),
            Implementation::new(CLIENT_NAME, env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(NEGOTIATED_VERSION)
    }
}

impl ClientHandler for RemexClientHandler {
    fn get_info(&self) -> ClientInfo {
        Self::client_info()
    }

    async fn create_message(
        &self,
        _params: CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, ErrorData> {
        Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            "Remex does not run model completions on behalf of an MCP server (sampling is not implemented)",
            None,
        ))
    }

    async fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            "Remex does not expose filesystem roots to an MCP server (roots is not implemented)",
            None,
        ))
    }

    async fn create_elicitation(
        &self,
        _request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            "Remex does not relay an MCP server's questions to the user (elicitation is not implemented)",
            None,
        ))
    }
}
