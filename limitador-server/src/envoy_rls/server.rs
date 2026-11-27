use opentelemetry::global;
use opentelemetry::propagation::Extractor;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use super::kuadrant_service::KuadrantService;
use crate::envoy_rls::server::envoy::config::core::v3::HeaderValue;
use crate::envoy_rls::server::envoy::service::ratelimit::v3::rate_limit_response::Code;
use crate::envoy_rls::server::envoy::service::ratelimit::v3::rate_limit_service_server::{
    RateLimitService, RateLimitServiceServer,
};
use crate::envoy_rls::server::envoy::service::ratelimit::v3::{
    RateLimitRequest, RateLimitResponse,
};
use crate::prometheus_metrics::PrometheusMetrics;
use crate::{Limiter, ShutdownPhase};
use limitador::limit::Context;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_stream::StreamExt;
use tonic::body::Body;
use tonic::codegen::http::HeaderMap;
use tonic::transport::server::{Connected, TcpIncoming};
use tonic::{async_trait, transport::Server, Request, Response, Status};
use tonic_middleware::{Middleware, MiddlewareLayer, ServiceBound};
use tracing::{Instrument, Level, Span};
use tracing_opentelemetry::{OpenTelemetrySpanExt, SetParentError};

include!("envoy_types.rs");

pub mod custom {
    pub mod service {
        pub mod ratelimit {
            #[allow(clippy::double_must_use)]
            pub mod v1 {
                tonic::include_proto!("kuadrant.service.ratelimit.v1");
            }
        }
    }
}

#[derive(PartialEq, Eq, Debug, Clone)]
pub enum RateLimitHeaders {
    None,
    DraftVersion03,
}

impl RateLimitHeaders {
    /// Turns an already-computed `response_header()` map (from either `CheckResult` or
    /// `ReserveResult`) into sorted gRPC header values - or drops it entirely when headers
    /// are disabled.
    pub fn headers_from_map(&self, headers: HashMap<String, String>) -> Vec<HeaderValue> {
        let mut headers: Vec<HeaderValue> = match self {
            RateLimitHeaders::None => Vec::default(),
            RateLimitHeaders::DraftVersion03 => headers
                .into_iter()
                .map(|(key, value)| HeaderValue { key, value })
                .collect(),
        };
        headers.sort_by(|a, b| a.key.cmp(&b.key));
        headers
    }
}

/// Server-side knobs for the `Reserve`/`Commit` RPCs (RFC 0021).
///
/// `--max-reservation-fraction`/`--max-reservation-ttl` are *not* here: both are
/// `RateLimiter`/`AsyncRateLimiter`-level settings (`RateLimiterBuilder::reservation_limits`),
/// applied once when the limiter is constructed. The fraction clamp needs each matching
/// counter's own `max_value` - already resolved internally by `reserve()` - rather than a
/// second, redundant lookup here; the ttl ceiling lives alongside it for the same reason
/// (a single place embedders configure both "how big" and "how long" a reservation may be).
#[derive(Debug, Clone, Default)]
pub struct ReservationConfig {
    /// When set, `Reserve`/`Commit` return `UNIMPLEMENTED` instead of doing anything.
    pub disable_reservations: bool,
}

pub struct MyRateLimiter {
    limiter: Arc<Limiter>,
    rate_limit_headers: RateLimitHeaders,
    metrics: Arc<PrometheusMetrics>,
}

impl MyRateLimiter {
    pub fn new(
        limiter: Arc<Limiter>,
        rate_limit_headers: RateLimitHeaders,
        metrics: Arc<PrometheusMetrics>,
    ) -> Self {
        Self {
            limiter,
            rate_limit_headers,
            metrics,
        }
    }
}

#[tonic::async_trait]
impl RateLimitService for MyRateLimiter {
    #[tracing::instrument(skip_all, fields(
        ratelimit.namespace,
        ratelimit.hits_addend,
        ratelimit.limited,
        ratelimit.limit_name,
        ratelimit.num_counters,
        ratelimit.most_restrictive.limit,
        ratelimit.most_restrictive.remaining,
        ratelimit.most_restrictive.reset_secs
    ))]
    async fn should_rate_limit(
        &self,
        request: Request<RateLimitRequest>,
    ) -> Result<Response<RateLimitResponse>, Status> {
        debug!("ShouldRateLimit Request received: {:?}", request);

        let mut values: Vec<HashMap<String, String>> = Vec::default();
        let (metadata, _ext, req) = request.into_parts();
        let namespace = req.domain;
        let rl_headers = RateLimitRequestHeaders::new(metadata.into_headers());
        let parent_context =
            global::get_text_map_propagator(|propagator| propagator.extract(&rl_headers));
        let span = Span::current();
        match span.set_parent(parent_context) {
            Ok(()) | Err(SetParentError::LayerNotFound | SetParentError::SpanDisabled) => {}
            Err(err) => debug!("Could not set parent trace context: {err}"),
        }

        if namespace.is_empty() {
            return Ok(Response::new(RateLimitResponse {
                overall_code: Code::Unknown.into(),
                statuses: vec![],
                request_headers_to_add: vec![],
                response_headers_to_add: vec![],
                raw_body: vec![],
                dynamic_metadata: None,
                quota: None,
            }));
        }

        span.record("ratelimit.namespace", namespace.as_str());
        let namespace = namespace.into();

        for descriptor in &req.descriptors {
            let mut map = HashMap::default();
            for entry in &descriptor.entries {
                map.insert(entry.key.clone(), entry.value.clone());
            }
            values.push(map);
        }

        // "hits_addend" is optional according to the spec, and should default
        // to 1, However, with the autogenerated structs it defaults to 0.
        let hits_addend = if req.hits_addend == 0 {
            1
        } else {
            req.hits_addend
        } as u64;
        span.record("ratelimit.hits_addend", hits_addend);

        let mut ctx = Context::default();
        ctx.list_binding("descriptors".to_string(), values);

        let rate_limited_resp = match &*self.limiter {
            Limiter::Blocking(limiter) => {
                limiter.check_rate_limited_and_update(&namespace, &ctx, hits_addend)
            }
            Limiter::Async(limiter) => {
                limiter
                    .check_rate_limited_and_update(&namespace, &ctx, hits_addend)
                    .await
            }
        };

        if let Err(e) = rate_limited_resp {
            // In this case we could return "Code::Unknown" but that's not
            // very helpful. When envoy receives "Unknown" it simply lets
            // the request pass and this cannot be configured using the
            // "failure_mode_deny" attribute, so it's equivalent to
            // returning "Code::Ok". That's why we return an "unavailable"
            // error here. What envoy does after receiving that kind of
            // error can be configured with "failure_mode_deny". The only
            // errors that can happen here have to do with connecting to the
            // limits storage, which should be temporary.
            error!("Error: {:?}", e);
            return Err(Status::unavailable("Service unavailable"));
        }

        let mut rate_limited_resp = rate_limited_resp.unwrap();
        span.record("ratelimit.limited", rate_limited_resp.limited);
        if let Some(ref name) = rate_limited_resp.limit_name {
            span.record("ratelimit.limit_name", name.as_str());
        }

        let response_headers = if self.rate_limit_headers != RateLimitHeaders::None {
            span.record("ratelimit.num_counters", rate_limited_resp.counters.len());
            rate_limited_resp.response_header()
        } else {
            HashMap::new()
        };

        let resp_code = if rate_limited_resp.limited {
            self.metrics.incr_limited_calls(
                &namespace,
                rate_limited_resp.limit_name.as_deref(),
                &ctx,
            );
            Code::OverLimit
        } else {
            self.metrics.incr_authorized_calls(&namespace, &ctx);
            self.metrics
                .incr_authorized_hits(&namespace, &ctx, hits_addend);
            Code::Ok
        };

        let reply = RateLimitResponse {
            overall_code: resp_code.into(),
            statuses: vec![],
            request_headers_to_add: vec![],
            response_headers_to_add: self.rate_limit_headers.headers_from_map(response_headers),
            raw_body: vec![],
            dynamic_metadata: None,
            quota: None,
        };

        Ok(Response::new(reply))
    }
}

struct RateLimitRequestHeaders {
    inner: HeaderMap,
}
impl RateLimitRequestHeaders {
    pub fn new(inner: HeaderMap) -> Self {
        Self { inner }
    }
}
impl Extractor for RateLimitRequestHeaders {
    fn get(&self, key: &str) -> Option<&str> {
        match self.inner.get(key) {
            Some(v) => v.to_str().ok(),
            None => None,
        }
    }

    fn keys(&self) -> Vec<&str> {
        self.inner.keys().map(|k| k.as_str()).collect()
    }
}

mod rls_proto {
    pub(crate) const RLS_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("rls");
    pub(crate) const KUADRANT_RLS_DESCRIPTOR_SET: &[u8] =
        tonic::include_file_descriptor_set!("kuadrantrls");
}

pub async fn run_envoy_rls_server(
    address: String,
    limiter: Arc<Limiter>,
    rate_limit_headers: RateLimitHeaders,
    metrics: Arc<PrometheusMetrics>,
    grpc_reflection_service: bool,
    reservation_config: ReservationConfig,
    mut shutdown: watch::Receiver<ShutdownPhase>,
) -> io::Result<()> {
    let rate_limiter =
        MyRateLimiter::new(limiter.clone(), rate_limit_headers.clone(), metrics.clone());
    let envoy_server = RateLimitServiceServer::new(rate_limiter);

    let kuadrant_svc = KuadrantService::new_with_reservation_config(
        limiter,
        metrics,
        reservation_config,
        rate_limit_headers,
    );
    let kuadrant_server =
        custom::service::ratelimit::v1::rate_limit_service_server::RateLimitServiceServer::new(
            kuadrant_svc,
        );

    let reflection_service = match grpc_reflection_service {
        false => None,
        true => Some(
            tonic_reflection::server::Builder::configure()
                .register_encoded_file_descriptor_set(rls_proto::RLS_DESCRIPTOR_SET)
                .register_encoded_file_descriptor_set(rls_proto::KUADRANT_RLS_DESCRIPTOR_SET)
                .build_v1()
                .unwrap(),
        ),
    };

    let incoming = TcpIncoming::bind(address.parse().map_err(io::Error::other)?)?;
    let incoming = shutdown_aware_connections(incoming, shutdown.clone());
    Server::builder()
        .layer(MiddlewareLayer::new(RequestIdMiddleware))
        .add_service(envoy_server)
        .add_service(kuadrant_server)
        .add_optional_service(reflection_service)
        .serve_with_incoming_shutdown(incoming, async move {
            let _ = shutdown
                .wait_for(|phase| *phase != ShutdownPhase::NotStarted)
                .await;
        })
        .await
        .map_err(io::Error::other)
}

fn shutdown_aware_connections(
    incoming: TcpIncoming,
    shutdown: watch::Receiver<ShutdownPhase>,
) -> impl tokio_stream::Stream<Item = io::Result<GrpcConnection>> {
    incoming.with_nodelay(Some(true)).map(move |connection| {
        let mut shutdown = shutdown.clone();
        connection.map(|stream| GrpcConnection {
            stream,
            force_shutdown: Some(Box::pin(async move {
                let _ = shutdown
                    .wait_for(|phase| *phase == ShutdownPhase::Forcing)
                    .await;
            })),
        })
    })
}

struct GrpcConnection {
    stream: TcpStream,
    force_shutdown: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl GrpcConnection {
    fn check_shutdown(&mut self, cx: &mut TaskContext<'_>) -> io::Result<()> {
        if let Some(shutdown) = &mut self.force_shutdown {
            if shutdown.as_mut().poll(cx).is_pending() {
                return Ok(());
            }
            self.force_shutdown = None;
        }
        Err(io::ErrorKind::ConnectionAborted.into())
    }
}

impl Connected for GrpcConnection {
    type ConnectInfo = <TcpStream as Connected>::ConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.stream.connect_info()
    }
}

impl AsyncRead for GrpcConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check_shutdown(cx)?;
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for GrpcConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check_shutdown(cx)?;
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        self.check_shutdown(cx)?;
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[derive(Default, Clone)]
pub struct RequestIdMiddleware;

#[async_trait]
impl<S> Middleware<S> for RequestIdMiddleware
where
    S: ServiceBound,
    S::Future: Send,
{
    async fn call(
        &self,
        req: tonic::codegen::http::Request<Body>,
        mut service: S,
    ) -> Result<tonic::codegen::http::Response<Body>, S::Error> {
        let span = if let Some(rid) = req.headers().get("X-Request-Id") {
            span!(
                Level::INFO,
                "grpc",
                "x-request-id" = rid.to_str().unwrap_or("invalid")
            )
        } else {
            span!(Level::INFO, "grpc")
        };
        let result = service.call(req).instrument(span).await?;
        Ok(result)
    }
}

#[cfg(test)]
pub mod tests {
    use lazy_static::lazy_static;
    use metrics_exporter_prometheus::PrometheusHandle;
    use tonic::IntoRequest;

    use limitador::limit::Limit;
    use limitador::RateLimiter;

    use crate::envoy_rls::server::envoy::extensions::common::ratelimit::v3::rate_limit_descriptor::Entry;
    use crate::envoy_rls::server::envoy::extensions::common::ratelimit::v3::RateLimitDescriptor;
    use crate::Configuration;

    // Setting recorder once for all test cases
    lazy_static! {
        pub static ref TEST_PROMETHEUS_HANDLE: Arc<PrometheusHandle> =
            Arc::new(PrometheusMetrics::init_handle());
    }

    use super::*;

    #[tokio::test]
    async fn forced_shutdown_closes_an_open_reflection_stream() {
        use std::time::Duration;
        use tokio_stream::wrappers::ReceiverStream;
        use tonic_reflection::pb::v1::{
            server_reflection_client::ServerReflectionClient,
            server_reflection_request::MessageRequest, ServerReflectionRequest,
        };

        let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = incoming.local_addr().unwrap();
        let (stop, mut shutdown) = watch::channel(ShutdownPhase::NotStarted);
        let incoming = shutdown_aware_connections(incoming, shutdown.clone());
        let reflection = tonic_reflection::server::Builder::configure()
            .build_v1()
            .unwrap();
        let mut server = tokio::spawn(
            Server::builder()
                .add_service(reflection)
                .serve_with_incoming_shutdown(incoming, async move {
                    let _ = shutdown
                        .wait_for(|phase| *phase != ShutdownPhase::NotStarted)
                        .await;
                }),
        );

        let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
            .unwrap()
            .connect_timeout(Duration::from_secs(2))
            .connect()
            .await
            .unwrap();
        let mut client = ServerReflectionClient::new(channel);
        let (requests, stream) = tokio::sync::mpsc::channel(1);
        requests
            .send(ServerReflectionRequest {
                host: String::new(),
                message_request: Some(MessageRequest::ListServices(String::new())),
            })
            .await
            .unwrap();
        let mut responses = client
            .server_reflection_info(ReceiverStream::new(stream))
            .await
            .unwrap()
            .into_inner();
        assert!(responses.message().await.unwrap().is_some());

        stop.send_replace(ShutdownPhase::Draining);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut server)
                .await
                .is_err(),
            "an open reflection stream should keep graceful shutdown pending"
        );
        stop.send_replace(ShutdownPhase::Forcing);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("forced shutdown should close the connection")
            .unwrap()
            .unwrap();
        assert!(!matches!(responses.message().await, Ok(Some(_))));
    }

    fn header_value(key: &str, value: &str) -> HeaderValue {
        HeaderValue {
            key: key.to_string(),
            value: value.to_string(),
        }
    }

    // All these tests use the in-memory storage implementation to simplify. We
    // know that some storage implementations like the Redis one trade
    // rate-limiting accuracy for performance. That would be a bit more
    // complicated to test.
    // Also, the logic behind these endpoints is well tested in the library,
    // that's why running some simple tests here should be enough.

    #[tokio::test]
    async fn test_returns_ok_and_overlimit_correctly() {
        let namespace = "test_namespace";
        let limit = Limit::new(
            namespace,
            1,
            60,
            vec!["descriptors[0]['req.method'] == 'GET'"
                .try_into()
                .expect("failed parsing!")],
            vec!["descriptors[0]['app.id']"
                .try_into()
                .expect("failed parsing!")],
        );

        let limiter = RateLimiter::new(10_000);
        limiter.add_limit(limit);

        let rate_limiter = MyRateLimiter::new(
            Arc::new(Limiter::Blocking(limiter)),
            RateLimitHeaders::DraftVersion03,
            Arc::new(PrometheusMetrics::new_with_handle(
                false,
                TEST_PROMETHEUS_HANDLE.clone(),
            )),
        );

        let req = RateLimitRequest {
            domain: namespace.to_string(),
            descriptors: vec![RateLimitDescriptor {
                entries: vec![
                    Entry {
                        key: "req.method".to_string(),
                        value: "GET".to_string(),
                    },
                    Entry {
                        key: "app.id".to_string(),
                        value: "1".to_string(),
                    },
                ],
                limit: None,
            }],
            hits_addend: 1,
        };

        // There's a limit of 1, so the first request should return "OK" and the
        // second "OverLimit".

        let response = rate_limiter
            .should_rate_limit(req.clone().into_request())
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.overall_code, i32::from(Code::Ok));
        assert_eq!(response.response_headers_to_add.len(), 3);
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Limit", "1, 1;w=60")));
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Remaining", "0")));
        let reset_header = response
            .response_headers_to_add
            .iter()
            .find(|h| h.key == "X-RateLimit-Reset")
            .unwrap();
        let reset_val: u64 = reset_header.value.parse().unwrap();
        assert!(reset_val <= 60);

        let response = rate_limiter
            .should_rate_limit(req.clone().into_request())
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.overall_code, i32::from(Code::OverLimit));
        assert_eq!(response.response_headers_to_add.len(), 3);
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Limit", "1, 1;w=60")));
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Remaining", "0")));
        let reset_header = response
            .response_headers_to_add
            .iter()
            .find(|h| h.key == "X-RateLimit-Reset")
            .unwrap();
        let reset_val: u64 = reset_header.value.parse().unwrap();
        assert!(reset_val <= 60);
    }

    #[tokio::test]
    async fn test_returns_ok_when_no_limits_apply() {
        // No limits saved
        let rate_limiter = MyRateLimiter::new(
            Arc::new(Limiter::new(Configuration::default()).await.unwrap()),
            RateLimitHeaders::DraftVersion03,
            Arc::new(PrometheusMetrics::new_with_handle(
                false,
                TEST_PROMETHEUS_HANDLE.clone(),
            )),
        );

        let req = RateLimitRequest {
            domain: "test_namespace".to_string(),
            descriptors: vec![RateLimitDescriptor {
                entries: vec![Entry {
                    key: "req.method".to_string(),
                    value: "GET".to_string(),
                }],
                limit: None,
            }],
            hits_addend: 1,
        }
        .into_request();

        let response = rate_limiter
            .should_rate_limit(req)
            .await
            .unwrap()
            .into_inner();

        assert_eq!(response.overall_code, i32::from(Code::Ok));
        assert_eq!(response.response_headers_to_add, vec![],);
    }

    #[tokio::test]
    async fn test_returns_unknown_when_domain_is_empty() {
        let rate_limiter = MyRateLimiter::new(
            Arc::new(Limiter::new(Configuration::default()).await.unwrap()),
            RateLimitHeaders::DraftVersion03,
            Arc::new(PrometheusMetrics::new_with_handle(
                false,
                TEST_PROMETHEUS_HANDLE.clone(),
            )),
        );

        let req = RateLimitRequest {
            domain: "".to_string(),
            descriptors: vec![RateLimitDescriptor {
                entries: vec![Entry {
                    key: "req.method".to_string(),
                    value: "GET".to_string(),
                }],
                limit: None,
            }],
            hits_addend: 1,
        }
        .into_request();

        let response = rate_limiter
            .should_rate_limit(req)
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.overall_code, i32::from(Code::Unknown));
        assert_eq!(response.response_headers_to_add, vec![],);
    }

    #[tokio::test]
    async fn test_takes_into_account_all_the_descriptors() {
        let limiter = RateLimiter::new(10_000);

        let namespace = "test_namespace";

        vec![
            Limit::new(
                namespace,
                10,
                60,
                vec!["descriptors[0].x == '1'"
                    .try_into()
                    .expect("failed parsing!")],
                vec!["descriptors[0].z".try_into().expect("failed parsing!")],
            ),
            Limit::new(
                namespace,
                0,
                60,
                vec![
                    "descriptors[0].x == '1'"
                        .try_into()
                        .expect("failed parsing!"),
                    "descriptors[1].y == '2'"
                        .try_into()
                        .expect("failed parsing!"),
                ],
                vec!["descriptors[0].z".try_into().expect("failed parsing!")],
            ),
        ]
        .into_iter()
        .for_each(|limit| {
            limiter.add_limit(limit);
        });

        let rate_limiter = MyRateLimiter::new(
            Arc::new(Limiter::Blocking(limiter)),
            RateLimitHeaders::DraftVersion03,
            Arc::new(PrometheusMetrics::new_with_handle(
                false,
                TEST_PROMETHEUS_HANDLE.clone(),
            )),
        );

        let req = RateLimitRequest {
            domain: namespace.to_string(),
            descriptors: vec![
                RateLimitDescriptor {
                    entries: vec![
                        Entry {
                            key: "x".to_string(),
                            value: "1".to_string(),
                        },
                        Entry {
                            key: "z".to_string(),
                            value: "1".to_string(),
                        },
                    ],
                    limit: None,
                },
                // If this is taken into account, the result will be "overlimit"
                // because of the second limit that has a max of 0.
                RateLimitDescriptor {
                    entries: vec![Entry {
                        key: "y".to_string(),
                        value: "2".to_string(),
                    }],
                    limit: None,
                },
            ],
            hits_addend: 1,
        };

        let response = rate_limiter
            .should_rate_limit(req.clone().into_request())
            .await
            .unwrap()
            .into_inner();

        assert_eq!(response.overall_code, i32::from(Code::OverLimit));
        assert_eq!(response.response_headers_to_add.len(), 3);
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Limit", "0, 0;w=60, 10;w=60")));
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Remaining", "0")));
        let reset_header = response
            .response_headers_to_add
            .iter()
            .find(|h| h.key == "X-RateLimit-Reset")
            .unwrap();
        let reset_val: u64 = reset_header.value.parse().unwrap();
        assert!(reset_val <= 60);
    }

    #[tokio::test]
    async fn test_takes_into_account_the_hits_addend_param() {
        let namespace = "test_namespace";
        let limit = Limit::new(
            namespace,
            10,
            60,
            vec!["descriptors[0].x == '1'"
                .try_into()
                .expect("failed parsing!")],
            vec!["descriptors[0].y".try_into().expect("failed parsing!")],
        );

        let limiter = RateLimiter::new(10_000);
        limiter.add_limit(limit);

        let rate_limiter = MyRateLimiter::new(
            Arc::new(Limiter::Blocking(limiter)),
            RateLimitHeaders::DraftVersion03,
            Arc::new(PrometheusMetrics::new_with_handle(
                false,
                TEST_PROMETHEUS_HANDLE.clone(),
            )),
        );

        let req = RateLimitRequest {
            domain: namespace.to_string(),
            descriptors: vec![RateLimitDescriptor {
                entries: vec![
                    Entry {
                        key: "x".to_string(),
                        value: "1".to_string(),
                    },
                    Entry {
                        key: "y".to_string(),
                        value: "1".to_string(),
                    },
                ],
                limit: None,
            }],
            hits_addend: 6,
        };

        // There's a limit of 10, "hits_addend" is 6, so the first request
        // should return "Ok" and the second "OverLimit".

        let response = rate_limiter
            .should_rate_limit(req.clone().into_request())
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.overall_code, i32::from(Code::Ok));
        assert_eq!(response.response_headers_to_add.len(), 3);
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Limit", "10, 10;w=60")));
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Remaining", "4")));
        let reset_header = response
            .response_headers_to_add
            .iter()
            .find(|h| h.key == "X-RateLimit-Reset")
            .unwrap();
        let reset_val: u64 = reset_header.value.parse().unwrap();
        assert!(reset_val <= 60);

        let response = rate_limiter
            .should_rate_limit(req.clone().into_request())
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.overall_code, i32::from(Code::OverLimit));
        assert_eq!(response.response_headers_to_add.len(), 3);
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Limit", "10, 10;w=60")));
        // The second request is rejected, so nothing was persisted this time - the counter is
        // unchanged from the first request (6 used, 4 remaining), not "as if" this rejected
        // request's hits_addend had also been applied.
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Remaining", "4")));
        let reset_header = response
            .response_headers_to_add
            .iter()
            .find(|h| h.key == "X-RateLimit-Reset")
            .unwrap();
        let reset_val: u64 = reset_header.value.parse().unwrap();
        assert!(reset_val <= 60);
    }

    #[tokio::test]
    async fn test_0_hits_addend_is_converted_to_1() {
        // "hits_addend" is optional according to the spec, and should default
        // to 1, However, with the autogenerated structs it defaults to 0.
        let namespace = "test_namespace";
        let limit = Limit::new(
            namespace,
            1,
            60,
            vec!["descriptors[0].x == '1'"
                .try_into()
                .expect("failed parsing!")],
            vec!["descriptors[0].y".try_into().expect("failed parsing!")],
        );

        let limiter = RateLimiter::new(10_000);
        limiter.add_limit(limit);

        let rate_limiter = MyRateLimiter::new(
            Arc::new(Limiter::Blocking(limiter)),
            RateLimitHeaders::DraftVersion03,
            Arc::new(PrometheusMetrics::new_with_handle(
                false,
                TEST_PROMETHEUS_HANDLE.clone(),
            )),
        );

        let req = RateLimitRequest {
            domain: namespace.to_string(),
            descriptors: vec![RateLimitDescriptor {
                entries: vec![
                    Entry {
                        key: "x".to_string(),
                        value: "1".to_string(),
                    },
                    Entry {
                        key: "y".to_string(),
                        value: "2".to_string(),
                    },
                ],
                limit: None,
            }],
            hits_addend: 0,
        };

        // There's a limit of 1, and hits_addend is converted to 1, so the first
        // request should return "OK" and the second "OverLimit".

        let response = rate_limiter
            .should_rate_limit(req.clone().into_request())
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.overall_code, i32::from(Code::Ok));
        assert_eq!(response.response_headers_to_add.len(), 3);
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Limit", "1, 1;w=60")));
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Remaining", "0")));
        let reset_header = response
            .response_headers_to_add
            .iter()
            .find(|h| h.key == "X-RateLimit-Reset")
            .unwrap();
        let reset_val: u64 = reset_header.value.parse().unwrap();
        assert!(reset_val <= 60);

        let response = rate_limiter
            .should_rate_limit(req.clone().into_request())
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.overall_code, i32::from(Code::OverLimit));
        assert_eq!(response.response_headers_to_add.len(), 3);
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Limit", "1, 1;w=60")));
        assert!(response
            .response_headers_to_add
            .contains(&header_value("X-RateLimit-Remaining", "0")));
        let reset_header = response
            .response_headers_to_add
            .iter()
            .find(|h| h.key == "X-RateLimit-Reset")
            .unwrap();
        let reset_val: u64 = reset_header.value.parse().unwrap();
        assert!(reset_val <= 60);
    }
}
