//! The `VehicleServer` gRPC service that AAOS's `GRPCVehicleHardware` calls.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio::task::JoinSet;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};
use tonic::{Request, Response, Status};

use crate::mapping::{Access, Property};
use crate::pb::vhal::{self, vehicle_server_server::VehicleServer};
use crate::signals::{SignalError, Signals};

type Stream_<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send + 'static>>;

/// The Vehicle HAL service backed by [`Signals`].
#[derive(Clone)]
pub struct Vhal {
    properties: Arc<HashMap<(i32, i32), Property>>,
    signals: Signals,
    /// What AAOS has subscribed to, for `Dump`. Updates go to every open stream regardless:
    /// AAOS's DefaultVehicleHal filters by its own subscriptions.
    subscribed: Arc<Mutex<HashSet<(i32, i32)>>>,
}

impl Vhal {
    pub fn new(properties: HashMap<(i32, i32), Property>, signals: Signals) -> Self {
        Self {
            properties: Arc::new(properties),
            signals,
            subscribed: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn property(&self, prop: i32, area: i32) -> Option<&Property> {
        self.properties.get(&(prop, area))
    }

    async fn set_value(&self, value: Option<vhal::VehiclePropValue>) -> vhal::StatusCode {
        let Some(value) = value else {
            return vhal::StatusCode::InvalidArg;
        };
        let Some(property) = self.property(value.prop, value.area_id) else {
            return vhal::StatusCode::InvalidArg;
        };
        if property.access != Access::ReadWrite {
            return vhal::StatusCode::AccessDenied;
        }
        let Some(converted) = property.to_actuation(&value) else {
            return vhal::StatusCode::InvalidArg;
        };
        match self.signals.actuate(property, converted).await {
            Ok(()) => vhal::StatusCode::Ok,
            Err(error) => {
                tracing::warn!(%error, property = %property.name, "actuation request failed");
                actuation_status(error.code())
            }
        }
    }
}

fn actuation_status(code: tonic::Code) -> vhal::StatusCode {
    match code {
        tonic::Code::Unavailable => vhal::StatusCode::NotAvailable,
        tonic::Code::InvalidArgument | tonic::Code::NotFound => vhal::StatusCode::InvalidArg,
        tonic::Code::PermissionDenied => vhal::StatusCode::AccessDenied,
        _ => vhal::StatusCode::InternalError,
    }
}

fn status(code: vhal::StatusCode) -> vhal::VehicleHalCallStatus {
    vhal::VehicleHalCallStatus {
        status_code: code as i32,
    }
}

// Bound work across independent signals while preserving request order for each signal.
async fn run_write_groups<F, Fut>(
    groups: Vec<Vec<(usize, vhal::VehiclePropValueRequest)>>,
    execute: F,
) -> Result<Vec<vhal::SetValueResult>, Status>
where
    F: Fn(Option<vhal::VehiclePropValue>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = vhal::StatusCode> + Send + 'static,
{
    const MAX_CONCURRENT_SIGNALS: usize = 16;
    let mut tasks = JoinSet::new();
    let mut completed = Vec::new();
    for group in groups {
        if tasks.len() == MAX_CONCURRENT_SIGNALS {
            completed.extend(
                tasks
                    .join_next()
                    .await
                    .expect("a task is running")
                    .map_err(|_| Status::internal("actuation task failed"))?,
            );
        }
        let execute = execute.clone();
        tasks.spawn(async move {
            let mut results = Vec::with_capacity(group.len());
            for (index, request) in group {
                results.push((
                    index,
                    vhal::SetValueResult {
                        request_id: request.request_id,
                        status: execute(request.value).await as i32,
                    },
                ));
            }
            results
        });
    }
    while let Some(result) = tasks.join_next().await {
        completed.extend(result.map_err(|_| Status::internal("actuation task failed"))?);
    }
    completed.sort_unstable_by_key(|(index, _)| *index);
    Ok(completed.into_iter().map(|(_, result)| result).collect())
}

#[tonic::async_trait]
impl VehicleServer for Vhal {
    type GetAllPropertyConfigStream = Stream_<vhal::VehiclePropConfig>;

    async fn get_all_property_config(
        &self,
        _: Request<()>,
    ) -> Result<Response<Self::GetAllPropertyConfigStream>, Status> {
        let mut configs: Vec<_> = self.properties.values().map(Property::config).collect();
        configs.sort_by_key(|c| c.prop);
        Ok(Response::new(Box::pin(tokio_stream::iter(
            configs.into_iter().map(Ok),
        ))))
    }

    async fn set_values(
        &self,
        request: Request<vhal::VehiclePropValueRequests>,
    ) -> Result<Response<vhal::SetValueResults>, Status> {
        let mut groups: HashMap<Option<String>, Vec<_>> = HashMap::new();
        for (index, request) in request.into_inner().requests.into_iter().enumerate() {
            let path = request
                .value
                .as_ref()
                .and_then(|value| self.property(value.prop, value.area_id))
                .map(|property| property.vss.clone());
            groups.entry(path).or_default().push((index, request));
        }
        let service = self.clone();
        let results = run_write_groups(groups.into_values().collect(), move |value| {
            let service = service.clone();
            async move { service.set_value(value).await }
        })
        .await?;
        Ok(Response::new(vhal::SetValueResults { results }))
    }

    async fn get_values(
        &self,
        request: Request<vhal::VehiclePropValueRequests>,
    ) -> Result<Response<vhal::GetValueResults>, Status> {
        let mut results = Vec::new();
        for r in request.into_inner().requests {
            let Some(asked) = r.value else {
                results.push(result(r.request_id, vhal::StatusCode::InvalidArg, None));
                continue;
            };
            let Some(property) = self.property(asked.prop, asked.area_id) else {
                results.push(result(r.request_id, vhal::StatusCode::InvalidArg, None));
                continue;
            };
            results.push(match self.signals.get(property).await {
                Ok(Some(value)) => result(r.request_id, vhal::StatusCode::Ok, Some(value)),
                Ok(None) => result(r.request_id, vhal::StatusCode::NotAvailable, None),
                // A newer value was already streamed; the caller reads again.
                Err(SignalError::Outdated) => {
                    tracing::debug!(property = %property.name, "get raced a newer stream value");
                    result(r.request_id, vhal::StatusCode::TryAgain, None)
                }
                Err(e) => {
                    tracing::warn!(error = %e, property = %property.name, "get failed");
                    result(r.request_id, vhal::StatusCode::TryAgain, None)
                }
            });
        }
        Ok(Response::new(vhal::GetValueResults { results }))
    }

    async fn update_sample_rate(
        &self,
        request: Request<vhal::UpdateSampleRateRequest>,
    ) -> Result<Response<vhal::VehicleHalCallStatus>, Status> {
        let r = request.into_inner();
        // Updates are pushed as the databroker sends them; the rate is accepted, not enforced.
        Ok(Response::new(status(
            match self.property(r.prop, r.area_id) {
                Some(_) => vhal::StatusCode::Ok,
                None => vhal::StatusCode::InvalidArg,
            },
        )))
    }

    async fn check_health(
        &self,
        _: Request<()>,
    ) -> Result<Response<vhal::VehicleHalCallStatus>, Status> {
        Ok(Response::new(status(if self.signals.healthy().await {
            vhal::StatusCode::Ok
        } else {
            vhal::StatusCode::TryAgain
        })))
    }

    async fn dump(
        &self,
        _: Request<vhal::DumpOptions>,
    ) -> Result<Response<vhal::DumpResult>, Status> {
        let subscribed = self.subscribed.lock().expect("subscription lock").clone();
        let mut lines: Vec<String> = self
            .properties
            .values()
            .map(|p| {
                let sub = if subscribed.contains(&(p.prop, p.area)) {
                    " subscribed"
                } else {
                    ""
                };
                format!("{} {:#x} area {} <- {}{sub}", p.name, p.prop, p.area, p.vss)
            })
            .collect();
        lines.sort();
        Ok(Response::new(vhal::DumpResult {
            caller_should_dump_state: true,
            buffer: format!(
                "vxvhal {}\n{}\n",
                env!("CARGO_PKG_VERSION"),
                lines.join("\n")
            ),
            refresh_property_configs: false,
        }))
    }

    type StartPropertyValuesStreamStream = Stream_<vhal::VehiclePropValues>;

    async fn start_property_values_stream(
        &self,
        _: Request<()>,
    ) -> Result<Response<Self::StartPropertyValuesStreamStream>, Status> {
        // Properties already reported unavailable come first, for a stream opened mid-outage.
        let (unavailable, updates) = self.signals.open_stream();
        // A slow reader that falls behind skips the values it missed; the next ones still flow.
        let updates = BroadcastStream::new(updates).filter_map(|result| match result {
            Ok(values) => Some(Ok(values)),
            Err(error) => {
                tracing::warn!(%error, "property stream reader fell behind; updates were skipped");
                None
            }
        });
        let stream = tokio_stream::iter(unavailable.map(Ok)).chain(updates);
        Ok(Response::new(Box::pin(stream)))
    }

    async fn subscribe(
        &self,
        request: Request<vhal::SubscribeRequest>,
    ) -> Result<Response<vhal::VehicleHalCallStatus>, Status> {
        let Some(options) = request.into_inner().options else {
            return Ok(Response::new(status(vhal::StatusCode::InvalidArg)));
        };
        let areas = if options.area_ids.is_empty() {
            self.properties
                .keys()
                .filter_map(|(prop, area)| (*prop == options.prop_id).then_some(*area))
                .collect::<Vec<_>>()
        } else {
            options.area_ids
        };
        if areas.is_empty()
            || areas
                .iter()
                .any(|a| self.property(options.prop_id, *a).is_none())
        {
            return Ok(Response::new(status(vhal::StatusCode::InvalidArg)));
        }
        let mut subscribed = self.subscribed.lock().expect("subscription lock");
        subscribed.extend(areas.into_iter().map(|a| (options.prop_id, a)));
        Ok(Response::new(status(vhal::StatusCode::Ok)))
    }

    async fn unsubscribe(
        &self,
        request: Request<vhal::UnsubscribeRequest>,
    ) -> Result<Response<vhal::VehicleHalCallStatus>, Status> {
        let r = request.into_inner();
        self.subscribed
            .lock()
            .expect("subscription lock")
            .remove(&(r.prop_id, r.area_id));
        Ok(Response::new(status(vhal::StatusCode::Ok)))
    }

    async fn get_min_max_supported_values(
        &self,
        _: Request<vhal::GetMinMaxSupportedValuesRequest>,
    ) -> Result<Response<vhal::GetMinMaxSupportedValuesResult>, Status> {
        Err(Status::unimplemented(
            "no mapped property declares supported-value info",
        ))
    }

    async fn get_supported_values_lists(
        &self,
        _: Request<vhal::GetSupportedValuesListsRequest>,
    ) -> Result<Response<vhal::GetSupportedValuesListsResult>, Status> {
        Err(Status::unimplemented(
            "no mapped property declares supported-value info",
        ))
    }

    type StartSupportedValuesChangeStreamStream = Stream_<vhal::SupportedValuesChange>;

    async fn start_supported_values_change_stream(
        &self,
        _: Request<()>,
    ) -> Result<Response<Self::StartSupportedValuesChangeStreamStream>, Status> {
        // Nothing changes: an empty stream that stays open is what a caller expects.
        Ok(Response::new(Box::pin(tokio_stream::pending())))
    }
}

fn result(
    request_id: i64,
    code: vhal::StatusCode,
    value: Option<vhal::VehiclePropValue>,
) -> vhal::GetValueResult {
    vhal::GetValueResult {
        request_id,
        status: code as i32,
        value,
    }
}

#[cfg(test)]
mod actuation_tests {
    use super::{actuation_status, run_write_groups, vhal, vhal::StatusCode};
    use tonic::Code;

    #[tokio::test]
    async fn independent_signals_run_concurrently_and_same_signal_stays_ordered() {
        let request = |id, prop| {
            (
                id as usize,
                vhal::VehiclePropValueRequest {
                    request_id: id,
                    value: Some(vhal::VehiclePropValue {
                        prop,
                        ..Default::default()
                    }),
                },
            )
        };
        let groups = vec![vec![request(0, 1), request(1, 2)], vec![request(2, 3)]];
        let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let work = tokio::spawn(run_write_groups(groups, move |value| {
            let events = events.clone();
            let gate = gate.clone();
            async move {
                let prop = value.unwrap().prop;
                events.send(prop).unwrap();
                if prop == 1 {
                    gate.notified().await;
                }
                StatusCode::Ok
            }
        }));
        let mut first = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            vec![
                observed.recv().await.unwrap(),
                observed.recv().await.unwrap(),
            ]
        })
        .await
        .expect("independent signal did not start");
        first.sort();
        assert_eq!(first, vec![1, 3]);
        assert!(observed.try_recv().is_err());
        release.notify_one();
        assert_eq!(observed.recv().await, Some(2));
        let results = work.await.unwrap().unwrap();
        assert_eq!(
            results.iter().map(|r| r.request_id).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(results.iter().all(|r| r.status == StatusCode::Ok as i32));
    }

    #[test]
    fn databroker_errors_map_to_vhal_statuses() {
        for (grpc, vhal) in [
            (Code::Unavailable, StatusCode::NotAvailable),
            (Code::InvalidArgument, StatusCode::InvalidArg),
            (Code::NotFound, StatusCode::InvalidArg),
            (Code::PermissionDenied, StatusCode::AccessDenied),
            (Code::DeadlineExceeded, StatusCode::InternalError),
            (Code::Unauthenticated, StatusCode::InternalError),
        ] {
            assert_eq!(actuation_status(grpc), vhal);
        }
    }
}

#[cfg(test)]
mod subscription_tests {
    use super::{Signals, Vhal, vhal, vhal::vehicle_server_server::VehicleServer};
    use crate::mapping::Mapping;

    #[tokio::test]
    async fn empty_areas_subscribe_to_all_mapped_areas() {
        let mapping = Mapping::parse(
            "properties:\n  - {name: Left, prop: 123, area: 1, vss: A, type: float, change_mode: on_change}\n  - {name: Right, prop: 123, area: 2, vss: B, type: float, change_mode: on_change}",
        )
        .unwrap();
        let signals = Signals::new("http://127.0.0.1:55555", &mapping.properties).unwrap();
        let service = Vhal::new(mapping.index(), signals);
        let request = vhal::SubscribeRequest {
            options: Some(vhal::SubscribeOptions {
                prop_id: 123,
                ..Default::default()
            }),
        };
        let result = service
            .subscribe(tonic::Request::new(request))
            .await
            .unwrap();
        assert_eq!(result.into_inner().status_code, vhal::StatusCode::Ok as i32);
        let unknown = vhal::SubscribeRequest {
            options: Some(vhal::SubscribeOptions {
                prop_id: 999,
                ..Default::default()
            }),
        };
        let result = service
            .subscribe(tonic::Request::new(unknown))
            .await
            .unwrap();
        assert_eq!(
            result.into_inner().status_code,
            vhal::StatusCode::InvalidArg as i32
        );
        let subscriptions = service.subscribed.lock().unwrap();
        assert!(subscriptions.contains(&(123, 1)));
        assert!(subscriptions.contains(&(123, 2)));
        assert_eq!(subscriptions.len(), 2);
    }
}
