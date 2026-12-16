use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, CancelledNotificationParam,
    ClientRequest, JsonObject, RequestId, ServerResult, Tool,
};
use rmcp::service::{Peer, PeerRequestOptions, RoleClient, RunningService, ServiceError};
use rmcp::{ClientCacheConfig, ClientLifecycleMode, ClientServiceExt};

use super::handler::RemexClientHandler;
use super::spawn::{ServerProcess, SpawnRecipe};

type Running = RunningService<RoleClient, RemexClientHandler>;

const CONNECT_ATTEMPTS: u32 = 3;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const TOOL_TIMEOUT: Duration = Duration::from_secs(60);

const ABANDONED: &str = "Remex stopped waiting for the call";

const SHUT_DOWN: &str = "the connection was shut down";
const CLOSED: &str = "the transport is closed";

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub connect: Duration,
    pub tool: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self { connect: CONNECT_TIMEOUT, tool: TOOL_TIMEOUT }
    }
}

#[derive(Debug)]
pub enum McpConnectError {
    Timeout { timeout: Duration, stderr_tail: Option<String> },
    Spawn { attempts: u32, message: String },
    Handshake { attempts: u32, message: String, stderr_tail: Option<String> },
    Listing { message: String },
}

impl McpConnectError {
    pub fn reason(&self) -> String {
        let (summary, stderr_tail) = match self {
            Self::Timeout { timeout, stderr_tail } => (
                format!(
                    "it did not finish its handshake and tool listing within {}s",
                    timeout.as_secs()
                ),
                stderr_tail,
            ),
            Self::Spawn { attempts, message } => {
                (format!("it could not be started ({attempts} attempts): {message}"), &None)
            }
            Self::Handshake { attempts, message, stderr_tail } => (
                format!(
                    "it started but did not complete the MCP handshake ({attempts} attempts): \
                     {message}"
                ),
                stderr_tail,
            ),
            Self::Listing { message } => {
                (format!("it connected but could not list its tools: {message}"), &None)
            }
        };
        match stderr_tail {
            Some(tail) => format!("{summary}; the last lines it wrote to stderr:\n{tail}"),
            None => summary,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum McpCallError {
    #[error(
        "MCP server '{server}' did not answer within {}s; Remex stopped waiting and asked it to \
         cancel, but the server may still be running the call", timeout.as_secs()
    )]
    Timeout { server: String, timeout: Duration },
    #[error(
        "MCP server '{server}' asked for extra input mid-call (MCP multi-round tool requests); \
         Remex does not implement that flow, so the call was refused instead of being answered \
         on your behalf"
    )]
    InputRequired { server: String },
    #[error(
        "MCP server '{server}' turned the call into a long-running task (the MCP tasks \
         extension); Remex does not implement that flow"
    )]
    Task { server: String },
    #[error(
        "MCP server '{server}' closed the connection while the call was outstanding, so the \
         call may have run; it was not retried, so check its effect before calling again. \
         {restart}"
    )]
    CutOff { server: String, restart: String },
    #[error("MCP server '{server}' is not connected: {message}")]
    Disconnected { server: String, message: String },
    #[error("MCP server '{server}' returned a response Remex could not use: {message}")]
    Protocol { server: String, message: String },
}

#[derive(Debug, Clone)]
pub struct McpHandle(Arc<Connection>);

#[derive(Debug)]
struct Connection {
    name: String,
    recipe: SpawnRecipe,
    limits: Limits,
    live: tokio::sync::RwLock<Option<Live>>,
}

#[derive(Debug)]
struct Live {
    generation: u64,
    peer: Peer<RoleClient>,
    service: Running,
    process: ServerProcess,
}

impl McpHandle {
    #[cfg(test)]
    pub(crate) fn disconnected(name: &str, recipe: SpawnRecipe, limits: Limits) -> Self {
        Self(Arc::new(Connection {
            name: name.to_string(),
            recipe,
            limits,
            live: tokio::sync::RwLock::new(None),
        }))
    }

    #[cfg(test)]
    pub(crate) async fn wait_until_found_dead(&self) {
        while self.peer().await.is_ok_and(|(_, peer)| !peer.is_transport_closed()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn call_tool(
        &self,
        tool: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, McpCallError> {
        let (generation, peer) = self.peer().await?;
        match self.call_on(&peer, tool, arguments.clone()).await {
            Delivery::Answered(answer) => answer,
            Delivery::NeverSent => {
                let peer = self.reconnect(generation).await?;
                match self.call_on(&peer, tool, arguments).await {
                    Delivery::Answered(answer) => answer,
                    Delivery::NeverSent | Delivery::CutOff => Err(self.not_connected(CLOSED)),
                }
            }
            Delivery::CutOff => {
                let restart = match self.reconnect(generation).await {
                    Ok(_) => "Remex restarted the server for the next call".to_string(),
                    Err(err) => err.to_string(),
                };
                Err(McpCallError::CutOff { server: self.0.name.clone(), restart })
            }
        }
    }

    pub async fn shutdown(&self) {
        let live = self.0.live.write().await.take();
        if let Some(mut live) = live {
            let _ = live.service.close_with_timeout(SHUTDOWN_GRACE).await;
            live.process.stop(SHUTDOWN_GRACE).await;
        }
        self.0.recipe.cleanup_containers().await;
    }

    async fn peer(&self) -> Result<(u64, Peer<RoleClient>), McpCallError> {
        match self.0.live.read().await.as_ref() {
            Some(live) => Ok((live.generation, live.peer.clone())),
            None => Err(self.not_connected(SHUT_DOWN)),
        }
    }

    async fn reconnect(&self, saw: u64) -> Result<Peer<RoleClient>, McpCallError> {
        let mut guard = self.0.live.write().await;
        match guard.as_ref() {
            None => return Err(self.not_connected(SHUT_DOWN)),
            Some(live) if live.generation != saw => return Ok(live.peer.clone()),
            Some(_) => {}
        }
        let generation = saw.wrapping_add(1);
        let recipe = &self.0.recipe;
        let mut slot = None;
        let attempt = within(recipe, self.0.limits.connect, establish(recipe, &mut slot)).await;
        let ((peer, service), process) =
            keep_or_stop(attempt, slot).await.map_err(|err| self.not_connected(&err.reason()))?;
        let out = peer.clone();
        *guard = Some(Live { generation, peer, service, process });
        Ok(out)
    }

    async fn call_on(
        &self,
        peer: &Peer<RoleClient>,
        tool: &str,
        arguments: Option<JsonObject>,
    ) -> Delivery {
        let mut params = CallToolRequestParams::new(tool.to_string());
        params.arguments = arguments;
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
        let options = PeerRequestOptions::with_timeout(self.0.limits.tool);
        let handle = match peer.send_cancellable_request(request, options).await {
            Ok(handle) => handle,
            Err(ServiceError::TransportClosed) => return Delivery::NeverSent,
            Err(err) => return Delivery::Answered(Err(self.answer_error(err))),
        };
        let mut abandoned = CancelOnDrop(Some((peer.clone(), handle.id.clone())));
        let response = handle.await_response().await;
        abandoned.0 = None;
        match response {
            Ok(response) => Delivery::Answered(self.answer(response)),
            Err(ServiceError::TransportSend(_)) => Delivery::NeverSent,
            Err(ServiceError::TransportClosed) => Delivery::CutOff,
            Err(err) => Delivery::Answered(Err(self.answer_error(err))),
        }
    }

    fn answer(&self, response: ServerResult) -> Result<CallToolResult, McpCallError> {
        let server = self.0.name.clone();
        match response {
            ServerResult::CallToolResult(result) => Ok(result),
            ServerResult::InputRequiredResult(_) => Err(McpCallError::InputRequired { server }),
            ServerResult::CreateTaskResult(_) => Err(McpCallError::Task { server }),
            _ => Err(McpCallError::Protocol {
                server,
                message: "it answered with a response shape this version of Remex does not \
                          recognise"
                    .to_string(),
            }),
        }
    }

    fn answer_error(&self, err: ServiceError) -> McpCallError {
        let server = self.0.name.clone();
        match err {
            ServiceError::Timeout { timeout } => McpCallError::Timeout { server, timeout },
            err => McpCallError::Protocol { server, message: err.to_string() },
        }
    }

    fn not_connected(&self, message: &str) -> McpCallError {
        McpCallError::Disconnected { server: self.0.name.clone(), message: message.to_string() }
    }
}

struct CancelOnDrop(Option<(Peer<RoleClient>, RequestId)>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let Some((peer, id)) = self.0.take() else { return };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let reason = Some(ABANDONED.to_string());
                let _ =
                    peer.notify_cancelled(CancelledNotificationParam::new(Some(id), reason)).await;
            });
        }
    }
}

enum Delivery {
    Answered(Result<CallToolResult, McpCallError>),
    NeverSent,
    CutOff,
}

pub(crate) async fn connect(
    name: &str,
    recipe: SpawnRecipe,
    limits: Limits,
) -> Result<(McpHandle, Vec<Tool>), McpConnectError> {
    let mut slot = None;
    let attempt = async {
        let (peer, service) = establish(&recipe, &mut slot).await?;
        let tools = peer
            .list_all_tools()
            .await
            .map_err(|err| McpConnectError::Listing { message: err.to_string() })?;
        Ok((peer, service, tools))
    };
    let attempt = within(&recipe, limits.connect, attempt).await;
    let ((peer, service, tools), process) = keep_or_stop(attempt, slot).await?;

    let handle = McpHandle(Arc::new(Connection {
        name: name.to_string(),
        recipe,
        limits,
        live: tokio::sync::RwLock::new(Some(Live { generation: 0, peer, service, process })),
    }));
    Ok((handle, tools))
}

async fn within<T>(
    recipe: &SpawnRecipe,
    limit: Duration,
    attempt: impl std::future::Future<Output = Result<T, McpConnectError>>,
) -> Result<T, McpConnectError> {
    tokio::time::timeout(limit, attempt).await.map_err(|_| McpConnectError::Timeout {
        timeout: limit,
        stderr_tail: recipe.stderr_tail(),
    })?
}

async fn keep_or_stop<T>(
    attempt: Result<T, McpConnectError>,
    slot: Option<ServerProcess>,
) -> Result<(T, ServerProcess), McpConnectError> {
    match (attempt, slot) {
        (Ok(value), Some(process)) => Ok((value, process)),
        (attempt, process) => {
            if let Some(process) = process {
                process.stop(Duration::ZERO).await;
            }
            Err(attempt.err().unwrap_or_else(|| McpConnectError::Spawn {
                attempts: CONNECT_ATTEMPTS,
                message: "the server process was lost after the handshake".to_string(),
            }))
        }
    }
}

async fn establish(
    recipe: &SpawnRecipe,
    slot: &mut Option<ServerProcess>,
) -> Result<(Peer<RoleClient>, Running), McpConnectError> {
    let mut last: Option<McpConnectError> = None;
    for _ in 0..CONNECT_ATTEMPTS {
        let transport = match recipe.spawn() {
            Ok((process, pipes)) => {
                *slot = Some(process);
                pipes
            }
            Err(err) => {
                last = Some(McpConnectError::Spawn {
                    attempts: CONNECT_ATTEMPTS,
                    message: err.to_string(),
                });
                continue;
            }
        };
        match RemexClientHandler
            .serve_with_lifecycle(transport, ClientLifecycleMode::Initialize)
            .await
        {
            Ok(service) => {
                let peer = service.peer().clone();
                peer.set_response_cache_config(ClientCacheConfig::disabled()).await;
                return Ok((peer, service));
            }
            Err(err) => {
                if let Some(process) = slot.take() {
                    process.stop(Duration::ZERO).await;
                }
                last = Some(McpConnectError::Handshake {
                    attempts: CONNECT_ATTEMPTS,
                    message: err.to_string(),
                    stderr_tail: recipe.settled_stderr_tail().await,
                });
            }
        }
    }
    Err(last.unwrap_or_else(|| McpConnectError::Spawn {
        attempts: CONNECT_ATTEMPTS,
        message: format!("CONNECT_ATTEMPTS is {CONNECT_ATTEMPTS}, so no attempt was made"),
    }))
}
