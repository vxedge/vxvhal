# vxvhal

A server for Android Automotive's gRPC Vehicle HAL, backed by
[COVESA VSS](https://github.com/COVESA/vehicle_signal_specification) signals in an
[Eclipse Kuksa](https://github.com/eclipse-kuksa) databroker. In Kuksa's terms it is a consumer: it reads signals
and publishes none. It is part of vxedge, and is not an Eclipse Kuksa component.

```
AAOS guest                         vxvhal                          Kuksa databroker
CarService -> DefaultVehicleHal    VehicleServer (gRPC)            kuksa.val.v2
           -> GRPCVehicleHardware ─────────────────> mapping ─────> VSS signals <── zone ECUs, CAN, ...
```

AOSP ships `GRPCVehicleHardware` (since the `android14-release` branch), a Vehicle HAL that forwards every
call to a `VehicleServer` on another machine or VM. vxvhal is that server, built and tested against
`android17-release`. It reads values from a Kuksa databroker, converts each one
through a mapping table (VSS path to AAOS property ID, area and unit), and streams updates as the databroker
sends them.

## Status

| Call | Behavior |
|---|---|
| `GetAllPropertyConfig` | Every mapped property, with access from its mapping |
| `GetValues` | Reads the databroker now and converts; `NOT_AVAILABLE` until the signal has a value |
| `StartPropertyValuesStream` | Every update from the databroker, converted, with timestamps that only move forward |
| `Subscribe`, `Unsubscribe`, `UpdateSampleRate` | Accepted and recorded; updates are pushed as they arrive, the rate is not enforced |
| `CheckHealth` | `OK` when the databroker answers |
| `SetValues` | Forwards writable mappings through Databroker `Actuate`; read-only mappings return `ACCESS_DENIED` |
| Supported-value calls | Not used: no mapped property declares supported-value info |

The default mapping (`mappings/default.yaml`) carries five properties: `PERF_VEHICLE_SPEED` from
`Vehicle.Speed` (km/h to m/s), `ENGINE_RPM` from `Vehicle.Powertrain.CombustionEngine.Speed`, and
`PERF_ODOMETER` from `Vehicle.TraveledDistance`, and `GEAR_SELECTION` from
`Vehicle.Powertrain.Transmission.SelectedGear`, an enum mapped through the row's `values` table, and
`HVAC_TEMPERATURE_SET` from the driver's VSS HVAC temperature actuator.

Actuation development targets Databroker 0.7.2. The default mapping includes a single-seat HVAC temperature demo with a 16–28 °C range and 1 °C steps. The range and seat coverage describe the demo and must be adapted to the vehicle. A writable mapping uses `access: read_write` and must
refer to a VSS actuator served by a provider. For numeric mappings, the write uses
`(AAOS value - offset) / scale`. Enum mappings reverse the `values` table, which must be
one-to-one. Set `write_type` when the actuator's scalar type differs from the AAOS type.
The `type` and `write_type` fields accept `float`, `int32`, or `int64` for their respective type settings.

`SetValues` reports whether Databroker accepted the request. When no provider serves the
actuator, it returns `NOT_AVAILABLE`. The property stream reflects values the provider
publishes.

## Limits

- Its own gRPC port has no TLS or authentication, and listens on `0.0.0.0:9300` by default. Keep it on an isolated
  network, or set `--listen`.
- Missing VSS paths are logged and omitted from the subscription. Reads of those properties
  return `NOT_AVAILABLE`, and available properties continue streaming. Paths are checked again
  whenever vxvhal resubscribes.
- Sample rates are not enforced, including for the three properties declared continuous.

## What it is not

- Not a vendor Vehicle HAL, and not tested with CTS or VTS.
- Run against one AAOS guest so far: Cuttlefish with AAOS 26Q2 (Android 17, API 37). Speed and
  engine speed reached CarService on request, and speed over the property stream (`docs/aaos-cuttlefish.md`). Gear
  was read on request in the
  [vehicle gate](https://github.com/vxedge/vxperiments/tree/main/results/aaos-gate-2026-11-08). The odometer has not
  been read in AAOS. Nothing was timed.
- The live integration test passed against Databroker 0.7.1 and 0.7.2 with VSS 6.0.
  The default local container is 0.7.1. CI tests both releases by image digest.
- The mapping is hand-written. COVESA's AASIG binding and its `vspec2aaproperties` generator are the source of
  the pairs, but COVESA describes that mapping as needing an update, and it is one-way.

## Run

```
cargo run --release -- --databroker http://127.0.0.1:55555 --mapping mappings/default.yaml --listen 0.0.0.0:9300
```

In the AAOS guest, the Vehicle HAL must be the gRPC one, pointed at this address. Cuttlefish's auto guest
already is: `scripts/cuttlefish-vhal-proxy.sh` replaces Cuttlefish's host `vhal_proxy_server` with vxvhal
(`docs/aaos-cuttlefish.md`).

### Connect to a TLS-enabled Databroker

Use an HTTPS URL whose hostname or IP matches the broker certificate. For a private
CA, pass its PEM certificate. For a publicly trusted broker, the client uses the
bundled WebPKI roots when no CA file is supplied.

```bash
cargo run --locked --release -- \
  --databroker https://broker.example.com:55555 \
  --databroker-ca /path/to/ca.pem \
  --databroker-token-file /path/to/read.token
```

Give the JWT read access to the mapped VSS signals. Use a file readable by the
vxvhal process and rotate it by atomically replacing it. Each new Databroker RPC
reads the current file. A running subscription uses the credentials from when it
opened and picks up the new token when it reconnects. TLS and the token apply to
the Databroker connection. See [Limits](#limits) for the AAOS-facing listener.

## Test

```
cargo test                                   # unit tests
export VXVHAL_TEST_DATABROKER=$(scripts/databroker.sh)
cargo test --test databroker                 # against the pinned Kuksa databroker 0.7.1
scripts/databroker.sh stop
```

The integration test publishes `Vehicle.Speed` to the databroker. It checks that 72 km/h reads back through
`GetValues` as 20 m/s, and that a later 36 km/h arrives on the property stream as 10 m/s.

To test TLS and JWT against a native Databroker 0.7.2 release binary and its
release-matched VSS file, run the following with OpenSSL and Python 3 available:

```bash
scripts/test-databroker-auth.sh /path/to/databroker /path/to/vss_release_6.0.json
```

The script generates disposable credentials, starts the broker on a temporary
loopback port, and cleans up the broker and credentials after the test.

## Interfaces

Both APIs are vendored, pinned and unmodified (`proto/PROVENANCE.md`): AOSP's `VehicleServer.proto` and Vehicle
HAL types from `android17-release` (AAOS 26Q2, API level 37), and Kuksa's `kuksa.val.v2` from the databroker 0.7.1
release.

## Licence

Apache-2.0. See `LICENSE` and `NOTICE`.
