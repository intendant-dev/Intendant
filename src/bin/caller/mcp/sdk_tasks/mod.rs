//! Owner-only stdio MCP server adapter pinning the supported protocol versions
//! while delegating all tool and resource operations to [`IntendantServer`].

use super::IntendantServer;
use rmcp::{
    model::*,
    service::{RequestContext, RoleServer},
    ErrorData as McpError, ServerHandler,
};

pub(super) struct StdioTaskServer {
    inner: IntendantServer,
}

impl StdioTaskServer {
    pub(super) fn new(inner: IntendantServer) -> Self {
        Self { inner }
    }
}

impl ServerHandler for StdioTaskServer {
    fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [ProtocolVersion]> {
        // rmcp 3 also speaks 2026-07-28, whose subscriptions/listen contract
        // this adapter does not implement yet. Do not widen the base protocol
        // just because the SDK was upgraded.
        std::borrow::Cow::Borrowed(ProtocolVersion::known_up_to(&ProtocolVersion::V_2025_06_18))
    }

    fn get_info(&self) -> ServerInfo {
        let mut info = self.inner.get_info();
        info.protocol_version = ProtocolVersion::V_2025_06_18;
        info
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.inner.get_tool(name)
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        self.inner.list_tools(request, context).await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.inner.call_tool(request, context).await
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        self.inner.list_resources(request, context).await
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        self.inner.read_resource(request, context).await
    }

    #[allow(
        deprecated,
        reason = "stdio deliberately retains legacy resource subscriptions"
    )]
    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.inner.subscribe(request, context).await
    }

    #[allow(
        deprecated,
        reason = "stdio deliberately retains legacy resource subscriptions"
    )]
    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.inner.unsubscribe(request, context).await
    }
}
