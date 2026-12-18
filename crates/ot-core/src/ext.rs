use std::future::Future;
use std::pin::Pin;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::model::{CallToolRequestParams, CallToolResponse, Tool};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A set of tools mounted in the `ot` gateway under the prefix `<name>_`.
///
/// Construction must be cheap: `ot` runs one process per open project directory, so heavy state
/// (language servers, database pools, child processes) belongs behind a lazy cell, created on the
/// first call that needs it.
pub trait Extension: Send + Sync + 'static {
    /// Tools with their unprefixed names.
    fn tools(&self) -> Vec<Tool>;

    /// Calls one tool; `request.name` is already unprefixed.
    fn call(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> BoxFuture<'_, Result<CallToolResponse, ErrorData>>;
}

/// Adapts a service written with rmcp's `#[tool_router]` into an [`Extension`].
pub struct Routed<S> {
    service: S,
    router: ToolRouter<S>,
}

impl<S> Routed<S> {
    pub fn new(service: S, router: ToolRouter<S>) -> Self {
        Self { service, router }
    }
}

impl<S: Send + Sync + 'static> Extension for Routed<S> {
    fn tools(&self) -> Vec<Tool> {
        self.router.list_all()
    }

    fn call(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> BoxFuture<'_, Result<CallToolResponse, ErrorData>> {
        Box::pin(async move {
            let ctx = ToolCallContext::new(&self.service, request, context);
            self.router.call(ctx).await
        })
    }
}
