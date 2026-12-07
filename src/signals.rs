//! The Kuksa side: current values on demand, and a stream of AAOS property updates.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::broadcast;
use tonic::Request;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};

use crate::mapping::Property;
use crate::pb::kuksa::{self, val_client::ValClient};
use crate::pb::vhal;

/// How long to wait before resubscribing after the databroker drops or refuses the stream.
const RESUBSCRIBE_AFTER: Duration = Duration::from_secs(1);
/// Bound individual broker calls without imposing a deadline on an established stream.
const RPC_TIMEOUT: Duration = Duration::from_secs(2);

async fn bounded_rpc<T>(
    call: impl std::future::Future<Output = Result<T, tonic::Status>>,
) -> Result<T, tonic::Status> {
    tokio::time::timeout(RPC_TIMEOUT, call)
        .await
        .map_err(|_| tonic::Status::deadline_exceeded("Databroker request timed out"))?
}

/// The databroker connection and the update fan-out shared by every gRPC call.
#[derive(Clone)]
pub struct Signals {
    client: ValClient<Channel>,
    token_file: Option<PathBuf>,
    by_path: Arc<HashMap<String, Vec<Property>>>,
    updates: broadcast::Sender<vhal::VehiclePropValues>,
    /// The last timestamp sent per (prop, area). Android's proxy drops a value whose timestamp
    /// is older than the last one it saw, so timestamps must only move forward.
    last_ts: Arc<Mutex<HashMap<(i32, i32), TimestampState>>>,
}

#[derive(Default)]
struct TimestampState {
    source: Option<i64>,
    emitted: i64,
    unavailable: bool,
}

/// Why the databroker could not answer.
#[derive(Debug, thiserror::Error)]
pub enum SignalError {
    #[error("invalid databroker address {0}")]
    Address(String),
    #[error("Databroker CA and token options require an https:// endpoint")]
    InsecureCredentials,
    #[error("cannot configure Databroker TLS: {0}")]
    Tls(#[from] tonic::transport::Error),
    #[error("databroker call failed: {0}")]
    Call(#[from] tonic::Status),
}

impl Signals {
    /// Connects lazily: vxvhal serves (reporting values not available) while the databroker is
    /// still starting, and picks it up when it answers.
    pub fn new(databroker: &str, properties: &[Property]) -> Result<Self, SignalError> {
        Self::with_credentials(databroker, properties, None, None)
    }

    /// Configure upstream TLS and a rotating bearer token file.
    pub fn with_credentials(
        databroker: &str,
        properties: &[Property],
        ca_pem: Option<Vec<u8>>,
        token_file: Option<PathBuf>,
    ) -> Result<Self, SignalError> {
        let mut endpoint = Endpoint::from_shared(databroker.to_string())
            .map_err(|_| SignalError::Address(databroker.to_string()))?
            .connect_timeout(Duration::from_secs(2))
            .http2_keep_alive_interval(Duration::from_secs(30))
            .keep_alive_timeout(Duration::from_secs(10))
            .keep_alive_while_idle(true);
        match endpoint.uri().scheme_str() {
            Some("https") => {
                let tls = match ca_pem {
                    Some(pem) => ClientTlsConfig::new().ca_certificate(Certificate::from_pem(pem)),
                    None => ClientTlsConfig::new().with_webpki_roots(),
                };
                endpoint = endpoint.tls_config(tls)?;
            }
            Some("http") if ca_pem.is_some() || token_file.is_some() => {
                return Err(SignalError::InsecureCredentials);
            }
            Some("http") => {}
            _ => return Err(SignalError::Address(databroker.to_string())),
        }
        let channel = endpoint.connect_lazy();
        let mut by_path: HashMap<String, Vec<Property>> = HashMap::new();
        for p in properties {
            by_path.entry(p.vss.clone()).or_default().push(p.clone());
        }
        let (updates, _) = broadcast::channel(1024);
        Ok(Self {
            client: ValClient::new(channel),
            token_file,
            by_path: Arc::new(by_path),
            updates,
            last_ts: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    async fn request<T>(&self, message: T) -> Result<Request<T>, tonic::Status> {
        let mut request = Request::new(message);
        if let Some(path) = &self.token_file {
            let token = tokio::fs::read_to_string(path).await.map_err(|error| {
                tonic::Status::unauthenticated(format!(
                    "cannot read Databroker token file: {error}"
                ))
            })?;
            let token = token.trim();
            if token.is_empty() || token.bytes().any(|byte| byte.is_ascii_whitespace()) {
                return Err(tonic::Status::unauthenticated(
                    "invalid Databroker token file",
                ));
            }
            let mut value: tonic::metadata::MetadataValue<_> = format!("Bearer {token}")
                .parse()
                .map_err(|_| tonic::Status::unauthenticated("invalid Databroker token file"))?;
            value.set_sensitive(true);
            request.metadata_mut().insert("authorization", value);
        }
        Ok(request)
    }

    /// Updates for every mapped property, as they arrive from the databroker.
    pub fn subscribe(&self) -> broadcast::Receiver<vhal::VehiclePropValues> {
        self.updates.subscribe()
    }

    /// The current value of `property`, read from the databroker now. `Ok(None)` when the
    /// signal is absent, has no value yet, or has a value that does not convert.
    pub async fn get(
        &self,
        property: &Property,
    ) -> Result<Option<vhal::VehiclePropValue>, SignalError> {
        let request = kuksa::GetValuesRequest {
            signal_ids: vec![kuksa::SignalId {
                signal: Some(kuksa::signal_id::Signal::Path(property.vss.clone())),
            }],
        };
        let response =
            match bounded_rpc(self.client.clone().get_values(self.request(request).await?)).await {
                Ok(response) => response.into_inner(),
                Err(status) if status.code() == tonic::Code::NotFound => return Ok(None),
                Err(status) => return Err(status.into()),
            };
        Ok(response
            .data_points
            .first()
            .and_then(|dp| self.to_value(property, dp)))
    }

    /// Forward a request to the actuator provider. Only broker updates feed the AAOS stream.
    pub async fn actuate(
        &self,
        property: &Property,
        value: kuksa::value::TypedValue,
    ) -> Result<(), tonic::Status> {
        let request = self
            .request(kuksa::ActuateRequest {
                signal_id: Some(kuksa::SignalId {
                    signal: Some(kuksa::signal_id::Signal::Path(property.vss.clone())),
                }),
                value: Some(kuksa::Value {
                    typed_value: Some(value),
                }),
            })
            .await?;
        bounded_rpc(self.client.clone().actuate(request)).await?;
        Ok(())
    }

    /// Whether the databroker answers.
    pub async fn healthy(&self) -> bool {
        let Ok(request) = self.request(kuksa::GetServerInfoRequest {}).await else {
            return false;
        };
        bounded_rpc(self.client.clone().get_server_info(request))
            .await
            .is_ok()
    }

    /// Follows the databroker until the process ends, resubscribing after any failure.
    pub async fn run(self) {
        let mut missing = HashSet::new();
        loop {
            let paths = match self.available_paths(&mut missing).await {
                Ok(paths) if !paths.is_empty() => paths,
                Ok(_) => {
                    tokio::time::sleep(RESUBSCRIBE_AFTER).await;
                    continue;
                }
                Err(status) => {
                    tracing::warn!(%status, "cannot check databroker metadata");
                    tokio::time::sleep(RESUBSCRIBE_AFTER).await;
                    continue;
                }
            };
            let request = kuksa::SubscribeRequest {
                signal_paths: paths.clone(),
                buffer_size: 0,
                filter: None,
            };
            let subscription = async {
                self.client
                    .clone()
                    .subscribe(self.request(request).await?)
                    .await
            };
            match bounded_rpc(subscription).await {
                Ok(response) => {
                    tracing::info!(signals = paths.len(), "subscribed to the databroker");
                    let mut stream = response.into_inner();
                    loop {
                        match stream.message().await {
                            Ok(Some(update)) => self.publish(update),
                            Ok(None) => {
                                tracing::warn!("databroker ended the subscription");
                                break;
                            }
                            Err(status) => {
                                tracing::warn!(%status, "databroker subscription failed");
                                break;
                            }
                        }
                    }
                    // The last published values are no longer backed by a live subscription.
                    self.publish_unavailable();
                }
                Err(status) => {
                    tracing::warn!(%status, ?paths, "cannot subscribe to the databroker")
                }
            }
            tokio::time::sleep(RESUBSCRIBE_AFTER).await;
        }
    }

    async fn available_paths<'a>(
        &'a self,
        missing: &mut HashSet<&'a str>,
    ) -> Result<Vec<String>, tonic::Status> {
        let mut client = self.client.clone();
        let mut paths = Vec::new();
        for path in self.by_path.keys() {
            let response = bounded_rpc(
                client.list_metadata(
                    self.request(kuksa::ListMetadataRequest {
                        root: path.clone(),
                        filter: String::new(),
                    })
                    .await?,
                ),
            )
            .await;
            let exists = match response {
                Ok(response) => response
                    .into_inner()
                    .metadata
                    .iter()
                    .any(|m| m.path == *path),
                Err(status) if status.code() == tonic::Code::NotFound => false,
                Err(status) => return Err(status),
            };
            if exists {
                missing.remove(path.as_str());
                paths.push(path.clone());
            } else if missing.insert(path.as_str()) {
                tracing::warn!(%path, "mapped VSS path is absent from the databroker");
            }
        }
        Ok(paths)
    }

    fn publish(&self, update: kuksa::SubscribeResponse) {
        let mut values = Vec::new();
        for (path, dp) in &update.entries {
            for property in self.by_path.get(path).into_iter().flatten() {
                if let Some(v) = self.to_value(property, dp) {
                    values.push(v);
                }
            }
        }
        if !values.is_empty() {
            // No receiver means no AAOS stream is open yet; nothing is lost that `get` cannot read.
            let _ = self.updates.send(vhal::VehiclePropValues { values });
        }
    }

    fn publish_unavailable(&self) {
        let values = self
            .by_path
            .values()
            .flatten()
            .map(|property| vhal::VehiclePropValue {
                prop: property.prop,
                area_id: property.area,
                timestamp: self.unavailable_timestamp(property),
                status: vhal::VehiclePropertyStatus::NotAvailableGeneral as i32,
                ..Default::default()
            })
            .collect();
        let _ = self.updates.send(vhal::VehiclePropValues { values });
    }

    fn to_value(
        &self,
        property: &Property,
        dp: &kuksa::Datapoint,
    ) -> Option<vhal::VehiclePropValue> {
        let typed = dp.value.as_ref()?.typed_value.as_ref()?;
        // Invalid values must not advance the ordering state.
        let mut value = property.convert(typed, 0)?;
        value.timestamp = self.value_timestamp(property, dp.timestamp.as_ref())?;
        Some(value)
    }

    fn value_timestamp(
        &self,
        property: &Property,
        ts: Option<&prost_types::Timestamp>,
    ) -> Option<i64> {
        let source = match ts {
            Some(t) if (0..1_000_000_000).contains(&t.nanos) => Some(
                t.seconds
                    .checked_mul(1_000_000_000)?
                    .checked_add(i64::from(t.nanos))?,
            ),
            Some(_) => return None,
            None => None,
        };
        let mut last = self.last_ts.lock().expect("timestamp map lock");
        let state = last.entry((property.prop, property.area)).or_default();
        if let (Some(source), Some(previous)) = (source, state.source) {
            if source < previous {
                return None;
            }
            if source == previous && !state.unavailable {
                return Some(state.emitted);
            }
        }
        let next = state.emitted.checked_add(1)?;
        state.emitted = source.unwrap_or_else(now_ns).max(next);
        if source.is_some() {
            state.source = source;
        }
        state.unavailable = false;
        Some(state.emitted)
    }

    fn unavailable_timestamp(&self, property: &Property) -> i64 {
        let mut last = self.last_ts.lock().expect("timestamp map lock");
        let state = last.entry((property.prop, property.area)).or_default();
        state.emitted = now_ns().max(state.emitted.saturating_add(1));
        state.unavailable = true;
        state.emitted
    }
}

fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod timeout_tests {
    use super::Signals;
    use crate::mapping::Mapping;
    use crate::pb::kuksa::{Datapoint, Value, value::TypedValue};

    #[tokio::test]
    async fn timestamps_reject_old_values_and_recover_after_disconnect() {
        let mapping = Mapping::parse(include_str!("../mappings/default.yaml")).unwrap();
        let property = mapping
            .properties
            .iter()
            .find(|p| p.vss == "Vehicle.Speed")
            .unwrap();
        let signals = Signals::new("http://127.0.0.1:55555", &mapping.properties).unwrap();
        let point = |seconds, value| Datapoint {
            timestamp: Some(prost_types::Timestamp { seconds, nanos: 0 }),
            value: Some(Value {
                typed_value: Some(value),
            }),
        };
        let first = signals
            .to_value(property, &point(100, TypedValue::Float(36.0)))
            .unwrap();
        let duplicate = signals
            .to_value(property, &point(100, TypedValue::Float(36.0)))
            .unwrap();
        assert_eq!(first.timestamp, duplicate.timestamp);
        assert!(
            signals
                .to_value(property, &point(99, TypedValue::Float(72.0)))
                .is_none()
        );
        // An invalid value with a newer timestamp cannot suppress a valid update.
        assert!(
            signals
                .to_value(property, &point(200, TypedValue::String("invalid".into())))
                .is_none()
        );
        let newer = signals
            .to_value(property, &point(101, TypedValue::Float(72.0)))
            .unwrap();
        assert!(newer.timestamp > first.timestamp);
        let unavailable = signals.unavailable_timestamp(property);
        assert!(unavailable > newer.timestamp);
        let recovered = signals
            .to_value(property, &point(101, TypedValue::Float(72.0)))
            .unwrap();
        assert!(recovered.timestamp > unavailable);
        assert!(
            signals
                .to_value(property, &point(100, TypedValue::Float(36.0)))
                .is_none()
        );
    }

    #[tokio::test]
    async fn health_check_returns_when_broker_stalls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (_connection, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let signals = Signals::new(&format!("http://{address}"), &[]).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(4), signals.healthy())
            .await
            .expect("health check should have a deadline");
        assert!(!result);
        server.abort();
    }
}
