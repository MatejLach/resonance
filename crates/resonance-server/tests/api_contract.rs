//! Exhaustive programmatic API contract verification suite.
//!
//! Guarantees that **Resonance Core**, **Resonance Bridge**, their **OpenAPI 3.1** specifications
//! (`docs/api/openapi.{yaml,json}`, `docs/api/bridge-openapi.{yaml,json}`), and human-readable
//! API references (`docs/api/REST_API.md`, `docs/api/WEBSOCKET_EVENTS.md`) can **never** drift
//! out of sync:
//!
//! - **YAML ↔ JSON & `$ref` integrity**: Both `.json` and `.yaml` specs are valid OpenAPI 3.1.0,
//!   semantically identical, and every internal/cross-file `$ref` resolves.
//! - **Exact bidirectional route & HTTP method parity**: Every `(METHOD, path)` mounted by
//!   `resonance-server` and `resonance-bridge` (via single-source router macros) matches OpenAPI
//!   and `docs/api/REST_API.md` 1-to-1, with all `{path}` parameters declared.
//! - **Exact query parameter parity**: Every field on `AlbumQuery`, `PaginationQuery`, and
//!   `SearchQuery` matches its OpenAPI `in: query` parameters 1-to-1.
//! - **Compile-time exhaustive enum parity**: Every variant of all 13 API enums is matched
//!   exhaustively (adding a variant fails to compile) and asserted 1-to-1 against OpenAPI.
//! - **Compile-time exhaustive DTO field & type parity**: Every Core, Server, and Bridge struct
//!   is constructed with explicit fields (adding/renaming/removing a field fails to compile),
//!   serialized via `serde_json`, and validated bidirectionally against its OpenAPI schema
//!   (properties, required keys, recursive JSON types, secret exclusion, and zero dead schemas).
//! - **WebSocket `ServerEvent` parity**: Every variant's wire `"type"` tag and top-level payload
//!   fields are verified exhaustively against `docs/api/WEBSOCKET_EVENTS.md`.
//! - **Live wire conformance**: Real HTTP responses from booted `RunningServer` and `RunningBridge`
//!   instances are validated directly against their OpenAPI response schemas.

use resonance_bridge::{BridgeConfig, bridge_route_inventory, start_bridge_with_backends};
use resonance_core::{
    AddPlaylistTracksRequest, AddZoneDspInstanceRequest, Album, AlbumDetail, Artist, ArtistDetail,
    ArtistPhotoResponse,
    ArtworkPalette, AudioAnalysisReport, AudioAnalysisStatus, AudioCodec, AudioFormatSpec,
    AudioMeterSnapshot, BitPerfectModeRequest, BitPerfectModeResponse, BitPerfectPolicy,
    BitPerfectVerdict, CreateNetworkShareRequest, CreatePlaylistRequest, CreateZoneGroupRequest,
    DeviceCapabilities, DeviceStatus, DiscoverAlbumPick, DiscoverArtistPick, DiscoverConfig,
    DiscoverFeedbackAction, DiscoverFeedbackRequest, DiscoverLens, DiscoverMix, DiscoverOverview,
    DiscoverSpotlight, DiscoverTelemetrySummary, DiscoverTrackPick, DiscoveredDevice, DspTelemetry,
    EditorialImage, EditorialSection, EnablePluginRequest, EnrichLibraryRequest, EnrichmentReport,
    EnrichmentStatus, ErrorResponse, FactoryResetReport, FactoryResetRequest, GroupMemberSyncInfo,
    ImportM3uPlaylistRequest, ImportRemotePlaylistRequest, InstallPluginRequest, LibraryStats,
    LyricLine, LyricsProviderEntry, LyricsProviderInfo, MetadataConfig, NetworkShare,
    NetworkShareProtocol, NfsSecurity, NowPlayingMetadata, PaginatedResponse, PlaybackState,
    PlaybackStatus, Playlist, PlaylistDetail, PlaylistImportReport, PlaylistItem, PluginBlobInfo,
    PluginCapability, PluginCurveHandleBinding, PluginCurveHandlePoint, PluginCurveSeries,
    PluginDiscoverItem, PluginDiscoverShelf, PluginInfo, PluginManagerStatus, PluginNumberScale,
    PluginPermissions, PluginRuntimeKind,
    PluginSettingKind, PluginSettingOption, PluginSettingSchema, PluginSourceSearchResult,
    PluginSourceSyncMode, PluginSourceSyncReport, PluginSourceSyncRequest, PluginSourceSyncState,
    PluginSourceSyncStatus, PluginSourceTestResult, PluginSourceTrack, PluginStatus,
    PluginUiAction, PluginUiActionRequest, PluginUiActionResponse, PluginUiActionStyle,
    PluginUiCurveData, PluginUiElement, PluginUiEvaluateRequest, PluginUiEvaluateResponse,
    PluginUiSchema, PluginUiTableColumn, PluginUiTableRow, PluginUiTone, QueueItem, QueueOwnership,
    RemotePlaylistSummary, RendererKind, ReorderPlaylistRequest, ReorderZoneDspRequest, RepeatMode,
    ResonanceConfig, SaveDiscoverPlaylistRequest, ScanReport, SearchResults, ServerEvent,
    SetMemberSyncOffsetRequest, ShareMountStatus, ShareTestResult, SignalPath, SignalPathStage,
    SignalStageStatus, Track, TrackEnrichmentRecord, TrackListeningStats, TrackLyrics,
    TrackLyricsResponse, UpdatePlaylistRequest, UpdatePluginSettingsRequest,
    UpdateZoneDspInstanceRequest, UpdateZoneGroupRequest, UploadPluginBlobRequest, Zone,
    ZoneDspChainStatus, ZoneDspInstanceInfo, ZoneGroupInfo, ZoneKind,
};
use resonance_renderers::bridge_client::{
    BridgeDeviceInfo, BridgeErrorBody, BridgeInfoResponse, BridgeStateResponse,
};
use resonance_server::api::{
    AlbumQuery, AnalyzeAudioPayload, DiscoverQuery, EnqueuePayload, FolderPayload, HealthResponse,
    JumpPayload, ManualDevicePayload, MutePayload, PaginationQuery, PlayAlbumPayload,
    PlayPlaylistPayload, PlayTracksPayload, RepeatPayload, SearchQuery, SeekPayload,
    ShareActionResponse, ShufflePayload, VolumePayload,
};
use resonance_server::{server_route_inventory, start_server};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn load_spec_json(rel_path: &str) -> Value {
    let raw = std::fs::read_to_string(workspace_root().join(rel_path))
        .unwrap_or_else(|e| panic!("failed to read {rel_path}: {e}"));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON in {rel_path}: {e}"))
}

fn resolve_ref<'a>(ref_str: &str, current: &'a Value, core: &'a Value) -> &'a Value {
    let (root, pointer) = if let Some(rest) = ref_str.strip_prefix("#/") {
        (current, rest)
    } else if let Some(rest) = ref_str.strip_prefix("./openapi.yaml#/") {
        (core, rest)
    } else if let Some(rest) = ref_str.strip_prefix("./openapi.json#/") {
        (core, rest)
    } else {
        panic!("unsupported $ref format: {ref_str}");
    };
    let mut node = root;
    for segment in pointer.split('/') {
        let key = segment.replace("~1", "/").replace("~0", "~");
        node = node
            .get(&key)
            .unwrap_or_else(|| panic!("broken $ref `{ref_str}` at segment `{key}`"));
    }
    node
}

fn check_all_refs(current: &Value, core: &Value, node: &Value) {
    match node {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get("$ref") {
                let _ = resolve_ref(r, current, core);
            }
            for v in map.values() {
                check_all_refs(current, core, v);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                check_all_refs(current, core, v);
            }
        }
        _ => {}
    }
}

/// Validate a serialized JSON value against an OpenAPI 3.1 schema object (recursively).
fn validate_value_against_schema(
    ctx: &str,
    val: &Value,
    schema: &Value,
    current_doc: &Value,
    core_doc: &Value,
    strict_exact_keys: bool,
) -> Result<(), String> {
    if let Some(Value::String(r)) = schema.get("$ref") {
        let target = resolve_ref(r, current_doc, core_doc);
        let next_doc = if r.starts_with("./openapi.") {
            core_doc
        } else {
            current_doc
        };
        return validate_value_against_schema(ctx, val, target, next_doc, core_doc, strict_exact_keys);
    }

    if let Some(Value::Array(branches)) = schema.get("oneOf") {
        let mut errs = Vec::new();
        for (i, br) in branches.iter().enumerate() {
            match validate_value_against_schema(
                &format!("{ctx}.oneOf[{i}]"),
                val,
                br,
                current_doc,
                core_doc,
                strict_exact_keys,
            ) {
                Ok(()) => return Ok(()),
                Err(e) => errs.push(e),
            }
        }
        return Err(format!(
            "{ctx}: value {val} matched none of oneOf branches: {}",
            errs.join(" | ")
        ));
    }

    if let Some(expected_const) = schema.get("const")
        && val != expected_const
    {
        return Err(format!("{ctx}: expected const {expected_const}, got {val}"));
    }

    if let Some(Value::Array(allowed)) = schema.get("enum")
        && !allowed.contains(val)
    {
        return Err(format!("{ctx}: value {val} not in enum {allowed:?}"));
    }

    if let Some(type_val) = schema.get("type") {
        let allowed_types: Vec<&str> = match type_val {
            Value::String(s) => vec![s.as_str()],
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let actual = match val {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(n) => {
                if n.is_i64() || n.is_u64() {
                    if allowed_types.contains(&"integer") {
                        "integer"
                    } else {
                        "number"
                    }
                } else {
                    "number"
                }
            }
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        if !allowed_types.is_empty() && !allowed_types.contains(&actual) {
            return Err(format!(
                "{ctx}: expected type {allowed_types:?}, got {actual} ({val})"
            ));
        }
    }

    if let Value::Array(items) = val
        && let Some(item_schema) = schema.get("items")
    {
        for (idx, item) in items.iter().enumerate() {
            validate_value_against_schema(
                &format!("{ctx}[{idx}]"),
                item,
                item_schema,
                current_doc,
                core_doc,
                false,
            )?;
        }
    }

    if let Value::Object(obj) = val {
        if let Some(Value::Array(req)) = schema.get("required") {
            for r in req.iter().filter_map(Value::as_str) {
                if !obj.contains_key(r) {
                    return Err(format!("{ctx}: missing required key `{r}`"));
                }
            }
        }
        if let Some(Value::Object(props)) = schema.get("properties") {
            if strict_exact_keys {
                let actual_keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
                let schema_keys: BTreeSet<&str> = props.keys().map(String::as_str).collect();
                if actual_keys != schema_keys {
                    let missing_in_spec: Vec<&&str> =
                        actual_keys.difference(&schema_keys).collect();
                    let extra_in_spec: Vec<&&str> = schema_keys.difference(&actual_keys).collect();
                    return Err(format!(
                        "{ctx}: key mismatch! missing in OpenAPI: {missing_in_spec:?}; extra/stale in OpenAPI: {extra_in_spec:?}"
                    ));
                }
            }
            for (k, v) in obj {
                if let Some(prop_schema) = props.get(k) {
                    validate_value_against_schema(
                        &format!("{ctx}.{k}"),
                        v,
                        prop_schema,
                        current_doc,
                        core_doc,
                        false,
                    )?;
                } else if strict_exact_keys {
                    return Err(format!("{ctx}: unexpected key `{k}` not in OpenAPI schema"));
                }
            }
        } else if let Some(addl) = schema.get("additionalProperties")
            && addl.is_object()
        {
            for (k, v) in obj {
                validate_value_against_schema(
                    &format!("{ctx}.{k}"),
                    v,
                    addl,
                    current_doc,
                    core_doc,
                    false,
                )?;
            }
        }
    }

    Ok(())
}

// =============================================================================
// OpenAPI YAML ↔ JSON Parity & $ref Integrity
// =============================================================================

#[test]
fn contract_1_openapi_json_and_yaml_parity_and_ref_integrity() {
    let core = load_spec_json("docs/api/openapi.json");
    let bridge = load_spec_json("docs/api/bridge-openapi.json");

    for (name, doc) in [("openapi.json", &core), ("bridge-openapi.json", &bridge)] {
        assert_eq!(doc["openapi"], "3.1.0", "{name} must be OpenAPI 3.1.0");
        assert_eq!(
            doc["info"]["version"],
            resonance_core::API_VERSION_STR,
            "{name} info.version must be 1.0.0"
        );
        assert_eq!(
            doc["info"]["license"]["identifier"], "AGPL-3.0-or-later",
            "{name} license must be AGPL-3.0-or-later"
        );
        check_all_refs(doc, &core, doc);
    }
    assert_eq!(resonance_core::API_VERSION, 1);
    assert_eq!(resonance_core::BRIDGE_API_VERSION, 1);
    assert_eq!(resonance_core::ROOMS_API_VERSION, 1);
    assert_eq!(resonance_core::PLUGIN_ABI_VERSION, 1);

    // Verify every path & schema key in JSON also exists in YAML
    let core_yaml =
        std::fs::read_to_string(workspace_root().join("docs/api/openapi.yaml")).unwrap();
    let bridge_yaml =
        std::fs::read_to_string(workspace_root().join("docs/api/bridge-openapi.yaml")).unwrap();

    for (yaml, doc, label) in [
        (&core_yaml, &core, "openapi.yaml"),
        (&bridge_yaml, &bridge, "bridge-openapi.yaml"),
    ] {
        for path in doc["paths"].as_object().unwrap().keys() {
            assert!(
                yaml.contains(&format!("  {path}:")),
                "{label} is out of sync with JSON: missing path `{path}`"
            );
        }
        for schema_name in doc["components"]["schemas"].as_object().unwrap().keys() {
            assert!(
                yaml.contains(&format!("    {schema_name}:")),
                "{label} is out of sync with JSON: missing schema `{schema_name}`"
            );
        }
    }

    // JSON mirrors must reference ./openapi.json#/, never ./openapi.yaml#/
    let bridge_json_raw =
        std::fs::read_to_string(workspace_root().join("docs/api/bridge-openapi.json")).unwrap();
    assert!(
        !bridge_json_raw.contains("./openapi.yaml#/"),
        "docs/api/bridge-openapi.json must reference ./openapi.json#/, not ./openapi.yaml#/; run scripts/sync-openapi-json.sh"
    );

    // Full semantic YAML == JSON verification whenever `ruby` (stdlib Psych YAML) is available
    if let Ok(output) = std::process::Command::new("ruby")
        .current_dir(workspace_root())
        .args([
            "-ryaml",
            "-rjson",
            "-e",
            r#"
            def normalize_refs(obj)
              case obj
              when Hash
                obj.transform_values do |v|
                  if v.is_a?(String) && v.start_with?("./openapi.yaml#/")
                    v.sub("./openapi.yaml#/", "./openapi.json#/")
                  else
                    normalize_refs(v)
                  end
                end
              when Array
                obj.map { |v| normalize_refs(v) }
              else
                obj
              end
            end
            [
              ["docs/api/openapi.yaml", "docs/api/openapi.json"],
              ["docs/api/bridge-openapi.yaml", "docs/api/bridge-openapi.json"]
            ].each do |y, j|
              y_obj = normalize_refs(YAML.load_file(y))
              j_obj = JSON.parse(File.read(j))
              abort("DRIFT between #{y} and #{j}! Run scripts/sync-openapi-json.sh") unless y_obj == j_obj
            end
            "#,
        ])
        .output()
    {
        assert!(
            output.status.success(),
            "YAML/JSON parity check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

// =============================================================================
// Bidirectional Route, HTTP Method, Path Param & REST_API.md Parity
// =============================================================================

#[test]
fn contract_2_server_and_bridge_routes_exact_bidirectional_match() {
    let core = load_spec_json("docs/api/openapi.json");
    let bridge = load_spec_json("docs/api/bridge-openapi.json");
    let rest_md =
        std::fs::read_to_string(workspace_root().join("docs/api/REST_API.md")).unwrap();

    let extract_openapi_routes = |doc: &Value| -> BTreeSet<(String, String)> {
        let mut set = BTreeSet::new();
        for (path, item) in doc["paths"].as_object().unwrap() {
            for method in ["get", "post", "put", "patch", "delete", "head", "options"] {
                if item.get(method).is_some() {
                    set.insert((method.to_ascii_uppercase(), path.clone()));
                }
            }
        }
        set
    };

    // Core server routes: exact bidirectional set equality
    let live_core: BTreeSet<(String, String)> = server_route_inventory()
        .iter()
        .map(|(m, p)| ((*m).to_string(), (*p).to_string()))
        .collect();
    let spec_core = extract_openapi_routes(&core);
    assert_eq!(
        live_core, spec_core,
        "Resonance Core routes drifted from docs/api/openapi.json!\nOnly in Rust: {:?}\nOnly in OpenAPI: {:?}",
        live_core.difference(&spec_core).collect::<Vec<_>>(),
        spec_core.difference(&live_core).collect::<Vec<_>>()
    );

    // Bridge routes: exact bidirectional set equality
    let live_bridge: BTreeSet<(String, String)> = bridge_route_inventory()
        .iter()
        .map(|(m, p)| ((*m).to_string(), (*p).to_string()))
        .collect();
    let spec_bridge = extract_openapi_routes(&bridge);
    assert_eq!(
        live_bridge, spec_bridge,
        "Resonance Bridge routes drifted from docs/api/bridge-openapi.json!\nOnly in Rust: {:?}\nOnly in OpenAPI: {:?}",
        live_bridge.difference(&spec_bridge).collect::<Vec<_>>(),
        spec_bridge.difference(&live_bridge).collect::<Vec<_>>()
    );

    // Every `{param}` in every path must be declared in OpenAPI `parameters` (`in == "path"`)
    for (label, doc) in [("openapi.json", &core), ("bridge-openapi.json", &bridge)] {
        for (path, item) in doc["paths"].as_object().unwrap() {
            let mut path_params: BTreeSet<String> = BTreeSet::new();
            let mut rest = path.as_str();
            while let Some(open) = rest.find('{') {
                let after = &rest[open + 1..];
                let close = after
                    .find('}')
                    .unwrap_or_else(|| panic!("{label}: unclosed brace in path `{path}`"));
                path_params.insert(after[..close].to_string());
                rest = &after[close + 1..];
            }
            if path_params.is_empty() {
                continue;
            }
            for method in ["get", "post", "put", "patch", "delete"] {
                let Some(op) = item.get(method) else {
                    continue;
                };
                let mut declared = BTreeSet::new();
                if let Some(params) = op.get("parameters").and_then(Value::as_array) {
                    for p in params {
                        let resolved = if let Some(r) = p.get("$ref").and_then(Value::as_str) {
                            resolve_ref(r, doc, &core)
                        } else {
                            p
                        };
                        if resolved.get("in").and_then(Value::as_str) == Some("path") {
                            assert_eq!(
                                resolved.get("required").and_then(Value::as_bool),
                                Some(true),
                                "{label} {method} {path}: path parameter must be required"
                            );
                            if let Some(name) = resolved.get("name").and_then(Value::as_str) {
                                declared.insert(name.to_string());
                            }
                        }
                    }
                }
                assert_eq!(
                    path_params, declared,
                    "{label} {method} {path}: declared path params don't match URL placeholders"
                );
            }
        }
    }

    // Every Core route must also appear in docs/api/REST_API.md (except `/api/v1/events`,
    // which is documented in both REST_API.md and WEBSOCKET_EVENTS.md)
    for (_, path) in &live_core {
        // `/stream/track/{id_with_ext}` is shown as `/stream/track/{id}.{ext}` in prose tables
        let ok = if path == "/stream/track/{id_with_ext}" {
            rest_md.contains("/stream/track/{id}.{ext}")
        } else {
            rest_md.contains(path.as_str())
        };
        assert!(
            ok,
            "Route `{path}` is missing from docs/api/REST_API.md!"
        );
    }
}

// =============================================================================
// Query Parameter Structs ↔ OpenAPI `in: query` Parameters
// =============================================================================

#[test]
fn contract_3_query_parameters_match_rust_query_structs() {
    let core = load_spec_json("docs/api/openapi.json");

    let check_query = |path: &str, query_val: Value| {
        let rust_keys: BTreeSet<String> = query_val
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let spec_keys: BTreeSet<String> = core["paths"][path]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p.get("in").and_then(Value::as_str) == Some("query"))
            .map(|p| p["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            rust_keys, spec_keys,
            "Query parameters drifted on GET {path}!"
        );
    };

    // Exhaustive struct literals — adding/renaming a field fails to compile
    check_query(
        "/api/v1/albums",
        serde_json::to_value(AlbumQuery {
            codec: Some("flac".into()),
            min_sample_rate: Some(96_000),
            min_bit_depth: Some(24),
            genre: Some("Jazz".into()),
            lossless_only: Some(true),
            q: Some("Miles".into()),
            limit: Some(50),
            offset: Some(0),
        })
        .unwrap(),
    );
    for paginated_path in [
        "/api/v1/artists",
        "/api/v1/tracks",
        "/api/v1/playlists",
        "/api/v1/devices",
        "/api/v1/zones",
    ] {
        check_query(
            paginated_path,
            serde_json::to_value(PaginationQuery {
                limit: Some(100),
                offset: Some(0),
            })
            .unwrap(),
        );
    }
    check_query(
        "/api/v1/search",
        serde_json::to_value(SearchQuery {
            q: "Kind of Blue".into(),
        })
        .unwrap(),
    );
    check_query(
        "/stream/track/{id}/lossless.wav",
        serde_json::to_value(resonance_server::streaming::LosslessWavQuery {
            start_ms: Some(15_000),
        })
        .unwrap(),
    );
    check_query(
        "/stream/track/{id}/dsp.wav",
        serde_json::to_value(resonance_server::streaming::DspWavQuery {
            zone_id: Some("alsa:hw:1,0".into()),
            start_ms: Some(15_000),
        })
        .unwrap(),
    );
    check_query(
        "/api/v1/discover",
        serde_json::to_value(DiscoverQuery {
            lens: Some("hidden_gems".into()),
            limit: Some(20),
            seed: Some(42),
            seed_track_id: Some("trk-1".into()),
            refresh: Some(false),
        })
        .unwrap(),
    );
}

// =============================================================================
// Compile-Time Exhaustive Enum Parity (All 13 API Enums)
// =============================================================================

#[test]
fn contract_4_every_api_enum_matches_openapi_exhaustively() {
    let core = load_spec_json("docs/api/openapi.json");

    fn assert_string_enum<T: serde::Serialize>(
        core: &Value,
        schema_name: &str,
        variants: &[T],
    ) {
        let rust_vals: BTreeSet<String> = variants
            .iter()
            .map(|v| serde_json::to_value(v).unwrap().as_str().unwrap().to_string())
            .collect();
        let spec_vals: BTreeSet<String> = core["components"]["schemas"][schema_name]["enum"]
            .as_array()
            .unwrap_or_else(|| panic!("schema {schema_name} missing `enum` array"))
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            rust_vals, spec_vals,
            "Enum `{schema_name}` drifted between Rust and OpenAPI!"
        );
    }

    // Exhaustive matches guarantee that adding a variant to any enum fails to compile
    let codecs = [
        AudioCodec::Flac,
        AudioCodec::Alac,
        AudioCodec::Wav,
        AudioCodec::Aiff,
        AudioCodec::Dsd,
        AudioCodec::WavPack,
        AudioCodec::Mp3,
        AudioCodec::Aac,
        AudioCodec::OggVorbis,
        AudioCodec::Opus,
        AudioCodec::Unknown,
    ];
    for c in codecs {
        match c {
            AudioCodec::Flac
            | AudioCodec::Alac
            | AudioCodec::Wav
            | AudioCodec::Aiff
            | AudioCodec::Dsd
            | AudioCodec::WavPack
            | AudioCodec::Mp3
            | AudioCodec::Aac
            | AudioCodec::OggVorbis
            | AudioCodec::Opus
            | AudioCodec::Unknown => {}
        }
    }
    assert_string_enum(&core, "AudioCodec", &codecs);

    let renderers = [
        RendererKind::LocalAlsa,
        RendererKind::LocalCoreAudio,
        RendererKind::LocalWasapi,
        RendererKind::UpnpAv,
        RendererKind::OpenHome,
        RendererKind::SlimProto,
        RendererKind::Mpd,
        RendererKind::ResonanceBridge,
        RendererKind::Plugin,
    ];
    for r in renderers {
        match r {
            RendererKind::LocalAlsa
            | RendererKind::LocalCoreAudio
            | RendererKind::LocalWasapi
            | RendererKind::UpnpAv
            | RendererKind::OpenHome
            | RendererKind::SlimProto
            | RendererKind::Mpd
            | RendererKind::ResonanceBridge
            | RendererKind::Plugin => {}
        }
    }
    assert_string_enum(&core, "RendererKind", &renderers);

    let statuses = [
        DeviceStatus::Online,
        DeviceStatus::Offline,
        DeviceStatus::Sleeping,
        DeviceStatus::Unknown,
    ];
    for s in statuses {
        match s {
            DeviceStatus::Online
            | DeviceStatus::Offline
            | DeviceStatus::Sleeping
            | DeviceStatus::Unknown => {}
        }
    }
    assert_string_enum(&core, "DeviceStatus", &statuses);

    let zone_kinds = [
        ZoneKind::LocalOutput,
        ZoneKind::SingleRenderer,
        ZoneKind::GroupedRenderers,
    ];
    for z in zone_kinds {
        match z {
            ZoneKind::LocalOutput | ZoneKind::SingleRenderer | ZoneKind::GroupedRenderers => {}
        }
    }
    assert_string_enum(&core, "ZoneKind", &zone_kinds);

    let ownerships = [
        QueueOwnership::ServerOwned,
        QueueOwnership::RendererOwned,
        QueueOwnership::Hybrid,
    ];
    for o in ownerships {
        match o {
            QueueOwnership::ServerOwned
            | QueueOwnership::RendererOwned
            | QueueOwnership::Hybrid => {}
        }
    }
    assert_string_enum(&core, "QueueOwnership", &ownerships);

    let playback_statuses = [
        PlaybackStatus::Stopped,
        PlaybackStatus::Playing,
        PlaybackStatus::Paused,
        PlaybackStatus::Buffering,
        PlaybackStatus::Error,
    ];
    for p in playback_statuses {
        match p {
            PlaybackStatus::Stopped
            | PlaybackStatus::Playing
            | PlaybackStatus::Paused
            | PlaybackStatus::Buffering
            | PlaybackStatus::Error => {}
        }
    }
    assert_string_enum(&core, "PlaybackStatus", &playback_statuses);

    let repeats = [RepeatMode::Off, RepeatMode::Track, RepeatMode::Queue];
    for r in repeats {
        match r {
            RepeatMode::Off | RepeatMode::Track | RepeatMode::Queue => {}
        }
    }
    assert_string_enum(&core, "RepeatMode", &repeats);

    let stage_statuses = [
        SignalStageStatus::BitPerfect,
        SignalStageStatus::HardwareExclusive,
        SignalStageStatus::Enhanced,
        SignalStageStatus::NonBitPerfect,
        SignalStageStatus::Blocked,
    ];
    for s in stage_statuses {
        match s {
            SignalStageStatus::BitPerfect
            | SignalStageStatus::HardwareExclusive
            | SignalStageStatus::Enhanced
            | SignalStageStatus::NonBitPerfect
            | SignalStageStatus::Blocked => {}
        }
    }
    assert_string_enum(&core, "SignalStageStatus", &stage_statuses);

    let share_protos = [NetworkShareProtocol::Smb, NetworkShareProtocol::Nfs];
    for p in share_protos {
        match p {
            NetworkShareProtocol::Smb | NetworkShareProtocol::Nfs => {}
        }
    }
    assert_string_enum(&core, "NetworkShareProtocol", &share_protos);

    let nfs_secs = [
        NfsSecurity::Sys,
        NfsSecurity::Krb5,
        NfsSecurity::Krb5i,
        NfsSecurity::Krb5p,
    ];
    for s in nfs_secs {
        match s {
            NfsSecurity::Sys | NfsSecurity::Krb5 | NfsSecurity::Krb5i | NfsSecurity::Krb5p => {}
        }
    }
    assert_string_enum(&core, "NfsSecurity", &nfs_secs);

    let plugin_caps = [
        PluginCapability::AudioDsp,
        PluginCapability::MusicSource,
        PluginCapability::RendererProtocol,
        PluginCapability::MetadataProvider,
        PluginCapability::DiscoverProvider,
        PluginCapability::PlaybackObserver,
    ];
    for c in plugin_caps {
        match c {
            PluginCapability::AudioDsp
            | PluginCapability::MusicSource
            | PluginCapability::RendererProtocol
            | PluginCapability::MetadataProvider
            | PluginCapability::DiscoverProvider
            | PluginCapability::PlaybackObserver => {}
        }
    }
    assert_string_enum(&core, "PluginCapability", &plugin_caps);

    let plugin_runtimes = [PluginRuntimeKind::Wasm];
    for r in plugin_runtimes {
        match r {
            PluginRuntimeKind::Wasm => {}
        }
    }
    assert_string_enum(&core, "PluginRuntimeKind", &plugin_runtimes);

    let plugin_setting_kinds = [
        PluginSettingKind::Number,
        PluginSettingKind::Boolean,
        PluginSettingKind::String,
        PluginSettingKind::Select,
        PluginSettingKind::Secret,
        PluginSettingKind::File,
    ];
    for k in plugin_setting_kinds {
        match k {
            PluginSettingKind::Number
            | PluginSettingKind::Boolean
            | PluginSettingKind::String
            | PluginSettingKind::Select
            | PluginSettingKind::Secret
            | PluginSettingKind::File => {}
        }
    }
    assert_string_enum(&core, "PluginSettingKind", &plugin_setting_kinds);

    let plugin_scales = [PluginNumberScale::Linear, PluginNumberScale::Logarithmic];
    for s in plugin_scales {
        match s {
            PluginNumberScale::Linear | PluginNumberScale::Logarithmic => {}
        }
    }
    assert_string_enum(&core, "PluginNumberScale", &plugin_scales);

    let plugin_tones = [PluginUiTone::Muted, PluginUiTone::Info, PluginUiTone::Warning];
    for t in plugin_tones {
        match t {
            PluginUiTone::Muted | PluginUiTone::Info | PluginUiTone::Warning => {}
        }
    }
    assert_string_enum(&core, "PluginUiTone", &plugin_tones);

    let plugin_act_styles = [
        PluginUiActionStyle::Secondary,
        PluginUiActionStyle::Primary,
        PluginUiActionStyle::Danger,
    ];
    for a in plugin_act_styles {
        match a {
            PluginUiActionStyle::Secondary
            | PluginUiActionStyle::Primary
            | PluginUiActionStyle::Danger => {}
        }
    }
    assert_string_enum(&core, "PluginUiActionStyle", &plugin_act_styles);

    let plugin_statuses = [
        PluginStatus::Disabled,
        PluginStatus::Active,
        PluginStatus::Faulted,
    ];
    for s in plugin_statuses {
        match s {
            PluginStatus::Disabled | PluginStatus::Active | PluginStatus::Faulted => {}
        }
    }
    assert_string_enum(&core, "PluginStatus", &plugin_statuses);

    let sync_modes = [
        PluginSourceSyncMode::Incremental,
        PluginSourceSyncMode::Full,
    ];
    for m in sync_modes {
        match m {
            PluginSourceSyncMode::Incremental | PluginSourceSyncMode::Full => {}
        }
    }
    assert_string_enum(&core, "PluginSourceSyncMode", &sync_modes);

    let sync_states = [
        PluginSourceSyncState::Idle,
        PluginSourceSyncState::Running,
        PluginSourceSyncState::Stopping,
        PluginSourceSyncState::Completed,
        PluginSourceSyncState::Cancelled,
        PluginSourceSyncState::Failed,
    ];
    for st in sync_states {
        match st {
            PluginSourceSyncState::Idle
            | PluginSourceSyncState::Running
            | PluginSourceSyncState::Stopping
            | PluginSourceSyncState::Completed
            | PluginSourceSyncState::Cancelled
            | PluginSourceSyncState::Failed => {}
        }
    }
    assert_string_enum(&core, "PluginSourceSyncState", &sync_states);

    let discover_lenses = [
        DiscoverLens::ForgottenFavorites,
        DiscoverLens::HiddenGems,
        DiscoverLens::DustyAlbums,
        DiscoverLens::SonicNeighbors,
        DiscoverLens::DeepDive,
        DiscoverLens::FreshMix,
    ];
    for lens in discover_lenses {
        match lens {
            DiscoverLens::ForgottenFavorites
            | DiscoverLens::HiddenGems
            | DiscoverLens::DustyAlbums
            | DiscoverLens::SonicNeighbors
            | DiscoverLens::DeepDive
            | DiscoverLens::FreshMix => {}
        }
    }
    assert_string_enum(&core, "DiscoverLens", &discover_lenses);

    let feedback_actions = [
        DiscoverFeedbackAction::Love,
        DiscoverFeedbackAction::Dismiss,
        DiscoverFeedbackAction::Snooze,
        DiscoverFeedbackAction::Clear,
    ];
    for act in feedback_actions {
        match act {
            DiscoverFeedbackAction::Love
            | DiscoverFeedbackAction::Dismiss
            | DiscoverFeedbackAction::Snooze
            | DiscoverFeedbackAction::Clear => {}
        }
    }
    assert_string_enum(&core, "DiscoverFeedbackAction", &feedback_actions);

    // Tagged `oneOf` enums: BitPerfectVerdict & ShareMountStatus
    let verdicts = [
        BitPerfectVerdict::VerifiedBitPerfect,
        BitPerfectVerdict::VerifiedBitPerfectUnpacked,
        BitPerfectVerdict::EnhancedByPlugins {
            plugin_names: vec!["Software Volume & Balance".into()],
        },
        BitPerfectVerdict::NonBitPerfect {
            reason: "lossy source codec".into(),
        },
        BitPerfectVerdict::BlockedIncompatible {
            reason: "unsupported rate".into(),
        },
    ];
    for v in &verdicts {
        match v {
            BitPerfectVerdict::VerifiedBitPerfect
            | BitPerfectVerdict::VerifiedBitPerfectUnpacked
            | BitPerfectVerdict::EnhancedByPlugins { .. }
            | BitPerfectVerdict::NonBitPerfect { .. }
            | BitPerfectVerdict::BlockedIncompatible { .. } => {}
        }
        let val = serde_json::to_value(v).unwrap();
        validate_value_against_schema(
            "BitPerfectVerdict",
            &val,
            &core["components"]["schemas"]["BitPerfectVerdict"],
            &core,
            &core,
            true,
        )
        .unwrap();
    }
    assert_eq!(
        core["components"]["schemas"]["BitPerfectVerdict"]["oneOf"]
            .as_array()
            .unwrap()
            .len(),
        verdicts.len()
    );

    let mount_statuses = [
        ShareMountStatus::Mounted,
        ShareMountStatus::Unmounted,
        ShareMountStatus::Error {
            message: "permission denied".into(),
        },
    ];
    for m in &mount_statuses {
        match m {
            ShareMountStatus::Mounted
            | ShareMountStatus::Unmounted
            | ShareMountStatus::Error { .. } => {}
        }
        let val = serde_json::to_value(m).unwrap();
        validate_value_against_schema(
            "ShareMountStatus",
            &val,
            &core["components"]["schemas"]["ShareMountStatus"],
            &core,
            &core,
            true,
        )
        .unwrap();
    }
    assert_eq!(
        core["components"]["schemas"]["ShareMountStatus"]["oneOf"]
            .as_array()
            .unwrap()
            .len(),
        mount_statuses.len()
    );
}

// =============================================================================
// Compile-Time Exhaustive DTO Field & Type Parity (Every Schema Covered)
// =============================================================================

fn sample_track() -> Track {
    Track {
        id: "trk-1".into(),
        album_id: Some("alb-1".into()),
        album_title: Some("Kind of Blue".into()),
        artist_id: Some("art-1".into()),
        artist_name: Some("Miles Davis".into()),
        title: "So What".into(),
        track_number: Some(1),
        disc_number: Some(1),
        duration_ms: 562_000,
        composer: Some("Miles Davis".into()),
        genre: Some("Jazz".into()),
        year: Some(1959),
        codec: AudioCodec::Flac,
        sample_rate: 96_000,
        bit_depth: 24,
        channels: 2,
        file_path: "/srv/music/01.flac".into(),
        file_size_bytes: 184_000_000,
        artwork_id: Some("art-hash".into()),
        created_at: 1_766_700_000,
    }
}

fn sample_album() -> Album {
    Album {
        id: "alb-1".into(),
        title: "Kind of Blue".into(),
        album_artist_id: Some("art-1".into()),
        album_artist_name: Some("Miles Davis".into()),
        release_date: Some("1959-08-17".into()),
        genre: Some("Jazz".into()),
        label: Some("Columbia".into()),
        catalog_number: Some("CS 8163".into()),
        artwork_id: Some("art-hash".into()),
        track_count: 5,
        total_duration_ms: 2_744_000,
        primary_codec: Some(AudioCodec::Flac),
        max_sample_rate: Some(96_000),
        max_bit_depth: Some(24),
        created_at: 1_766_700_000,
    }
}

fn sample_artist() -> Artist {
    Artist {
        id: "art-1".into(),
        name: "Miles Davis".into(),
        sort_name: Some("Davis, Miles".into()),
        musicbrainz_id: Some("561d854a-6a28-4aa7-8c99-323e6ce46c2a".into()),
        artwork_id: Some("deadbeef".into()),
        photo_media_id: Some("media-artist-1".into()),
        album_count: 1,
        track_count: 5,
        created_at: 1_766_700_000,
    }
}

fn sample_signal_path() -> SignalPath {
    SignalPath {
        verdict: BitPerfectVerdict::VerifiedBitPerfect,
        source_format: AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
        },
        output_format: AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
        },
        exclusive_mode: true,
        software_volume_bypassed: true,
        hardware_clock_rate_hz: 96_000,
        stages: vec![SignalPathStage {
            name: "Source".into(),
            detail: "FLAC 24-bit / 96 kHz".into(),
            status: SignalStageStatus::BitPerfect,
        }],
        dsp_telemetry: Some(DspTelemetry {
            processing_speed_x: 42.5,
            clipped_samples: 0,
            peak_dbfs: -0.4,
        }),
    }
}

fn sample_capabilities() -> DeviceCapabilities {
    DeviceCapabilities {
        supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
        native_sample_rates: vec![44_100, 48_000, 96_000],
        native_bit_depths: vec![16, 24],
        max_sample_rate: Some(96_000),
        max_bit_depth: Some(24),
        supports_gapless: true,
        supports_seek: true,
        supports_hardware_volume: false,
        exclusive_hardware_path: true,
        protocol_info: vec!["http-get:*:audio/flac:*".into()],
    }
}

fn sample_device() -> DiscoveredDevice {
    DiscoveredDevice {
        id: "alsa:hw:1,0".into(),
        name: "USB DAC".into(),
        manufacturer: Some("Topping".into()),
        model: Some("D90 III".into()),
        address: "hw:1,0".into(),
        renderer_kind: RendererKind::LocalAlsa,
        status: DeviceStatus::Online,
        capabilities: sample_capabilities(),
        discovery_method: "alsa".into(),
        control_url: Some("http://192.168.1.40/control".into()),
        rendering_control_url: Some("http://192.168.1.40/render".into()),
        connection_manager_url: Some("http://192.168.1.40/cm".into()),
        openhome_playlist_url: Some("http://192.168.1.40/pl".into()),
        openhome_volume_url: Some("http://192.168.1.40/vol".into()),
        openhome_time_url: Some("http://192.168.1.40/time".into()),
        last_error: Some("none".into()),
    }
}

fn sample_playback_state() -> PlaybackState {
    PlaybackState {
        status: PlaybackStatus::Playing,
        current_track: Some(sample_track()),
        current_queue_index: Some(0),
        position_ms: 12_345,
        duration_ms: 562_000,
        hardware_volume: Some(80),
        muted: false,
        repeat_mode: RepeatMode::Off,
        shuffle: false,
        autoplay: false,
        signal_path: Some(sample_signal_path()),
        last_error: Some("none".into()),
    }
}

fn sample_zone_group_info() -> ZoneGroupInfo {
    ZoneGroupInfo {
        leader_zone_id: "zone-1".into(),
        members: vec![GroupMemberSyncInfo {
            zone_id: "zone-1".into(),
            name: "Studio DAC".into(),
            renderer_kind: RendererKind::LocalAlsa,
            sync_offset_ms: 0,
            measured_drift_ms: 1,
            measured_rtt_ms: 2,
            status: PlaybackStatus::Playing,
        }],
        max_drift_ms: 1,
        in_sync: true,
        sync_lead_ms: 120,
        last_sync_epoch_ms: Some(1_766_700_000_000),
    }
}

fn sample_zone() -> Zone {
    Zone {
        id: "zone-1".into(),
        name: "Studio DAC".into(),
        kind: ZoneKind::LocalOutput,
        device_id: "alsa:hw:1,0".into(),
        renderer_kind: RendererKind::LocalAlsa,
        queue_ownership: QueueOwnership::ServerOwned,
        bit_perfect_policy: BitPerfectPolicy {
            require_hardware_exclusive: true,
            allow_lossless_container_unpack: true,
            forbid_software_volume: true,
        },
        capabilities: sample_capabilities(),
        state: sample_playback_state(),
        queue_len: 1,
        group: Some(sample_zone_group_info()),
        member_of_group_id: Some("group-1".into()),
    }
}

fn sample_network_share() -> NetworkShare {
    NetworkShare {
        id: "share-1".into(),
        name: "NAS".into(),
        protocol: NetworkShareProtocol::Smb,
        host: "192.168.1.20".into(),
        share_path: "music".into(),
        mount_point: "/tmp/mounts/share-1".into(),
        authenticated: true,
        username: Some("music".into()),
        domain: Some("WORKGROUP".into()),
        read_only: true,
        protocol_version: Some("3.1.1".into()),
        nfs_security: Some(NfsSecurity::Sys),
        extra_options: Some("noserverino".into()),
        auto_mount: true,
        status: ShareMountStatus::Mounted,
        created_at: 1_766_700_000,
        updated_at: 1_766_700_000,
    }
}

fn sample_scan_report() -> ScanReport {
    ScanReport {
        scanned_files: 10,
        added_tracks: 10,
        updated_tracks: 0,
        removed_tracks: 0,
        skipped_unchanged: 0,
        errors: vec![],
        suppressed_errors: 0,
        duration_ms: 42,
    }
}

fn sample_meters() -> AudioMeterSnapshot {
    AudioMeterSnapshot {
        left_rms_db: -18.0,
        right_rms_db: -17.5,
        left_peak_db: -6.0,
        right_peak_db: -5.5,
        left_peak_hold_db: -4.0,
        right_peak_hold_db: -3.5,
        spectrum_bands: vec![0.25; 24],
        waveform_left: vec![0.1; 48],
        waveform_right: vec![-0.1; 48],
        live_hardware_tap: true,
    }
}

fn sample_plugin_setting_option() -> PluginSettingOption {
    PluginSettingOption {
        value: "bs2b".into(),
        label: "BS2B Standard".into(),
    }
}

fn sample_plugin_setting_schema() -> PluginSettingSchema {
    PluginSettingSchema {
        key: "volume".into(),
        label: "Volume".into(),
        description: Some("Software level".into()),
        kind: PluginSettingKind::Number,
        default: json!(80),
        min: Some(0.0),
        max: Some(100.0),
        step: Some(1.0),
        unit: Some("%".into()),
        scale: PluginNumberScale::Linear,
        options: vec![sample_plugin_setting_option()],
    }
}

fn sample_plugin_permissions() -> PluginPermissions {
    PluginPermissions {
        allowed_hosts: vec!["api.example.org".into()],
        allow_lan: false,
        kv_storage: true,
    }
}

fn sample_plugin_info() -> PluginInfo {
    let mut settings = serde_json::Map::new();
    settings.insert("volume".into(), json!(80));
    PluginInfo {
        id: "org.resonance.dsp.software-volume".into(),
        name: "Software Volume & Balance".into(),
        version: "1.0.0".into(),
        api_version: 1,
        author: "Resonance Project".into(),
        description: "64-bit floating-point software volume".into(),
        license: Some("AGPL-3.0-or-later".into()),
        homepage: Some("https://github.com/MatejLach/resonance".into()),
        runtime: PluginRuntimeKind::Wasm,
        capabilities: vec![PluginCapability::AudioDsp],
        affects_bit_perfect: true,
        permissions: sample_plugin_permissions(),
        settings_schema: vec![sample_plugin_setting_schema()],
        ui: Some(PluginUiSchema {
            title: Some("Software Volume".into()),
            elements: vec![PluginUiElement::Slider {
                setting_key: "volume".into(),
            }],
        }),
        settings,
        configured_secrets: vec!["api_token".into()],
        enabled: false,
        status: PluginStatus::Disabled,
        priority: 100,
        digest_blake3: "deadbeef".into(),
        installed_at: 1_700_000_000,
        fault_count: 0,
        last_error: None,
        sync_status: Some(PluginSourceSyncStatus::idle(
            "org.example.source",
            "Example Source",
        )),
    }
}

#[test]
fn contract_5_every_dto_struct_matches_openapi_schema_fields_and_types() {
    let core = load_spec_json("docs/api/openapi.json");
    let bridge = load_spec_json("docs/api/bridge-openapi.json");

    let mut checked_core: BTreeSet<&'static str> = [
        // Covered exhaustively in contract_4
        "AudioCodec",
        "RendererKind",
        "DeviceStatus",
        "ZoneKind",
        "QueueOwnership",
        "PlaybackStatus",
        "RepeatMode",
        "SignalStageStatus",
        "BitPerfectVerdict",
        "NetworkShareProtocol",
        "NfsSecurity",
        "ShareMountStatus",
        "PluginCapability",
        "PluginRuntimeKind",
        "PluginSettingKind",
        "PluginNumberScale",
        "PluginUiTone",
        "PluginUiActionStyle",
        "PluginStatus",
        "PluginSourceSyncMode",
        "PluginSourceSyncState",
    ]
    .into_iter()
    .collect();

    let mut assert_core_dto = |schema_name: &'static str, value: Value| {
        checked_core.insert(schema_name);
        let schema = &core["components"]["schemas"][schema_name];
        assert!(
            schema.is_object(),
            "Core OpenAPI missing schema `{schema_name}`"
        );
        validate_value_against_schema(schema_name, &value, schema, &core, &core, true)
            .unwrap_or_else(|e| panic!("Core DTO contract violation: {e}"));
    };

    // System & Error
    assert_core_dto(
        "ApiErrorBody",
        serde_json::to_value(ErrorResponse::new("bit_perfect_blocked", "example error")).unwrap(),
    );
    assert_core_dto(
        "AlbumPage",
        serde_json::to_value(PaginatedResponse::new(vec![sample_album()], 1, 200, 0)).unwrap(),
    );
    assert_core_dto(
        "ArtistPage",
        serde_json::to_value(PaginatedResponse::new(vec![sample_artist()], 1, 200, 0)).unwrap(),
    );
    assert_core_dto(
        "TrackPage",
        serde_json::to_value(PaginatedResponse::new(vec![sample_track()], 1, 500, 0)).unwrap(),
    );
    assert_core_dto(
        "PlaylistPage",
        serde_json::to_value(PaginatedResponse::<Playlist>::new(Vec::new(), 0, 200, 0)).unwrap(),
    );
    assert_core_dto(
        "DevicePage",
        serde_json::to_value(PaginatedResponse::<DiscoveredDevice>::new(Vec::new(), 0, 200, 0))
            .unwrap(),
    );
    assert_core_dto(
        "ZonePage",
        serde_json::to_value(PaginatedResponse::<Zone>::new(Vec::new(), 0, 200, 0)).unwrap(),
    );
    assert_core_dto(
        "HealthResponse",
        serde_json::to_value(HealthResponse {
            status: "ok",
            version: "0.1.0",
            api_version: resonance_core::API_VERSION,
            plugin_abi_version: resonance_core::PLUGIN_ABI_VERSION,
            bit_perfect_enforced: true,
            lan_api_enabled: false,
        })
        .unwrap(),
    );

    // Bit-perfect & Signal Path
    assert_core_dto(
        "AudioFormatSpec",
        serde_json::to_value(AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
        })
        .unwrap(),
    );
    assert_core_dto(
        "BitPerfectPolicy",
        serde_json::to_value(BitPerfectPolicy {
            require_hardware_exclusive: true,
            allow_lossless_container_unpack: true,
            forbid_software_volume: true,
        })
        .unwrap(),
    );
    assert_core_dto(
        "SignalPathStage",
        serde_json::to_value(SignalPathStage {
            name: "Output".into(),
            detail: "hw:1,0".into(),
            status: SignalStageStatus::HardwareExclusive,
        })
        .unwrap(),
    );
    assert_core_dto(
        "SignalPath",
        serde_json::to_value(sample_signal_path()).unwrap(),
    );

    // Library
    assert_core_dto("Artist", serde_json::to_value(sample_artist()).unwrap());
    assert_core_dto("Album", serde_json::to_value(sample_album()).unwrap());
    assert_core_dto("Track", serde_json::to_value(sample_track()).unwrap());
    assert_core_dto(
        "AlbumDetail",
        serde_json::to_value(AlbumDetail {
            album: sample_album(),
            tracks: vec![sample_track()],
        })
        .unwrap(),
    );
    assert_core_dto(
        "ArtistDetail",
        serde_json::to_value(ArtistDetail {
            artist: sample_artist(),
            albums: vec![sample_album()],
        })
        .unwrap(),
    );
    assert_core_dto(
        "ArtistPhotoResponse",
        serde_json::to_value(ArtistPhotoResponse {
            artist_id: "art-1".into(),
            photo_media_id: Some("media-artist-1".into()),
            artwork_id: Some("deadbeef".into()),
        })
        .unwrap(),
    );
    assert_core_dto(
        "LibraryStats",
        serde_json::to_value(LibraryStats {
            total_tracks: 100,
            total_albums: 10,
            total_artists: 5,
            lossless_tracks: 100,
            hi_res_tracks: 40,
            total_duration_ms: 10_000_000,
            music_folders: vec!["/srv/music".into()],
        })
        .unwrap(),
    );
    assert_core_dto(
        "SearchResults",
        serde_json::to_value(SearchResults {
            query: "Miles".into(),
            artists: vec![sample_artist()],
            albums: vec![sample_album()],
            tracks: vec![sample_track()],
        })
        .unwrap(),
    );
    assert_core_dto(
        "FolderPayload",
        serde_json::to_value(FolderPayload {
            path: "/srv/music".into(),
            background: true,
        })
        .unwrap(),
    );
    assert_core_dto(
        "ScanReport",
        serde_json::to_value(sample_scan_report()).unwrap(),
    );
    assert_core_dto(
        "LibraryScanStatus",
        serde_json::to_value(resonance_core::LibraryScanStatus {
            scanning: true,
            phase: "scanning".into(),
            target_label: Some("NAS Music (nas:/music)".into()),
            scanned_files: 42,
            added_tracks: 40,
            updated_tracks: 1,
            skipped_unchanged: 1,
            error_count: 0,
            current_path: Some("/mnt/music/Artist/Album/01.flac".into()),
            last_report: Some(sample_scan_report()),
        })
        .unwrap(),
    );
    assert_core_dto(
        "ScanRequest",
        serde_json::to_value(resonance_core::ScanRequest {
            full: true,
            background: true,
        })
        .unwrap(),
    );

    // Now Playing, Lyrics, Palette, Meters & Enrichment
    let lyric_line = LyricLine {
        time_ms: Some(12_000),
        text: "Hello".into(),
    };
    assert_core_dto("LyricLine", serde_json::to_value(&lyric_line).unwrap());
    let lyrics = TrackLyrics {
        track_id: "trk-1".into(),
        synced: true,
        lines: vec![lyric_line],
        source: "lrclib".into(),
    };
    assert_core_dto("TrackLyrics", serde_json::to_value(&lyrics).unwrap());
    let palette = ArtworkPalette {
        dominant_hex: 0x3b2366,
        accent_hex: 0xc084fc,
        secondary_hex: 0x38bdf8,
        background_top_hex: 0x1d1333,
        background_bottom_hex: 0x0b0c12,
        surface_hex: 0x171426,
        glow_hex: 0x7c3aed,
    };
    assert_core_dto("ArtworkPalette", serde_json::to_value(&palette).unwrap());
    let lyrics_prov_info = LyricsProviderInfo {
        id: "lrclib".into(),
        name: "LRCLIB".into(),
        kind: "builtin".into(),
        enabled: true,
        has_lyrics: true,
        synced: true,
    };
    assert_core_dto(
        "LyricsProviderInfo",
        serde_json::to_value(&lyrics_prov_info).unwrap(),
    );
    let lyrics_prov_entry = LyricsProviderEntry {
        provider_id: "lrclib".into(),
        provider_name: "LRCLIB".into(),
        synced: true,
        lines: lyrics.lines.clone(),
        attribution: Some("LRCLIB".into()),
        source_url: Some("https://lrclib.net".into()),
    };
    assert_core_dto(
        "LyricsProviderEntry",
        serde_json::to_value(&lyrics_prov_entry).unwrap(),
    );
    assert_core_dto(
        "TrackLyricsResponse",
        serde_json::to_value(TrackLyricsResponse {
            track_id: "trk-1".into(),
            lyrics: Some(lyrics.clone()),
            providers: vec![lyrics_prov_entry],
            available_providers: vec![lyrics_prov_info.clone()],
        })
        .unwrap(),
    );
    let editorial_section = EditorialSection {
        provider_id: "org.example.wikipedia".into(),
        provider_name: "Wikipedia".into(),
        title: "Biography".into(),
        body: "American jazz trumpeter and bandleader.".into(),
        source_url: Some("https://en.wikipedia.org/wiki/Miles_Davis".into()),
        attribution: Some("Wikipedia · CC BY-SA 4.0".into()),
    };
    assert_core_dto(
        "EditorialSection",
        serde_json::to_value(&editorial_section).unwrap(),
    );
    let editorial_image = EditorialImage {
        media_id: "0123456789abcdef01234567".into(),
        provider_id: "org.example.wikipedia".into(),
        provider_name: "Wikimedia Commons".into(),
        caption: Some("Miles Davis live in 1955".into()),
        attribution: Some("Tom Palumbo".into()),
        license: Some("CC BY-SA 2.0".into()),
        source_url: Some("https://commons.wikimedia.org/wiki/File:Miles.jpg".into()),
        width: 800,
        height: 600,
    };
    assert_core_dto(
        "EditorialImage",
        serde_json::to_value(&editorial_image).unwrap(),
    );
    assert_core_dto(
        "NowPlayingMetadata",
        serde_json::to_value(NowPlayingMetadata {
            track_id: "trk-1".into(),
            lyrics: Some(lyrics),
            palette,
            album_notes: Some("Recorded in NYC".into()),
            artist_bio: Some("Jazz legend".into()),
            similar_artists: vec!["John Coltrane".into()],
            other_albums_by_artist: vec![sample_album()],
            album_tracks: vec![sample_track()],
            record_label: Some("Columbia".into()),
            catalog_number: Some("CS 8163".into()),
            release_date: Some("1959-08-17".into()),
            lyrics_providers: vec![lyrics_prov_info],
            editorial_sections: vec![editorial_section],
            artist_gallery: vec![editorial_image],
        })
        .unwrap(),
    );
    assert_core_dto(
        "AudioMeterSnapshot",
        serde_json::to_value(sample_meters()).unwrap(),
    );
    assert_core_dto(
        "MetadataConfig",
        serde_json::to_value(MetadataConfig {
            enrich_on_import: true,
            enable_lrclib_lyrics: true,
            lrclib_base_url: "https://lrclib.net".into(),
            enable_musicbrainz: true,
            musicbrainz_base_url: "https://musicbrainz.org".into(),
            write_enriched_metadata_to_files: false,
        })
        .unwrap(),
    );
    assert_core_dto(
        "EnrichLibraryRequest",
        serde_json::to_value(EnrichLibraryRequest {
            force: false,
            track_ids: vec!["trk-1".into()],
        })
        .unwrap(),
    );
    let enrich_report = EnrichmentReport {
        tracks_processed: 5,
        lyrics_fetched: 3,
        musicbrainz_matched: 4,
        db_records_enriched: 5,
        files_written_on_disk: 0,
        skipped_already_enriched: 0,
        cache_hits: 1,
        rate_limited_providers: vec!["MusicBrainz".into()],
        friendly_notice: Some("Paused briefly".into()),
        errors: vec![],
    };
    assert_core_dto(
        "EnrichmentReport",
        serde_json::to_value(&enrich_report).unwrap(),
    );
    assert_core_dto(
        "EnrichmentStatus",
        serde_json::to_value(EnrichmentStatus {
            in_progress: true,
            current_track: Some("So What".into()),
            completed_tracks: 2,
            total_tracks: 5,
            lrclib_rate_limited_secs: Some(0),
            musicbrainz_rate_limited_secs: Some(15),
            notice: Some("Working".into()),
            last_report: Some(enrich_report),
        })
        .unwrap(),
    );
    assert_core_dto(
        "TrackEnrichmentRecord",
        serde_json::to_value(TrackEnrichmentRecord {
            track_id: "trk-1".into(),
            lyrics_text: Some("[00:01.00]Hello".into()),
            lyrics_synced: true,
            lyrics_source: Some("lrclib".into()),
            lrclib_status: Some("found".into()),
            musicbrainz_status: Some("found".into()),
            musicbrainz_recording_id: Some("rec-1".into()),
            musicbrainz_release_id: Some("rel-1".into()),
            musicbrainz_artist_id: Some("art-1".into()),
            isrc: Some("USSM19900001".into()),
            enriched_composer: Some("Miles Davis".into()),
            enriched_genre: Some("Jazz".into()),
            enriched_year: Some(1959),
            enriched_release_date: Some("1959-08-17".into()),
            enriched_label: Some("Columbia".into()),
            enriched_catalog_number: Some("CS 8163".into()),
            enriched_at: 1_766_700_000,
            disk_written_at: Some(1_766_700_001),
        })
        .unwrap(),
    );

    // Discover & Local Audio Feature Analysis DTOs
    assert_core_dto(
        "DiscoverConfig",
        serde_json::to_value(DiscoverConfig {
            enable_listenbrainz_similarity: false,
            listenbrainz_labs_base_url: "https://labs.api.listenbrainz.org".into(),
            enable_audio_analysis: true,
            analyze_on_import: true,
            forgotten_days_threshold: 60,
        })
        .unwrap(),
    );
    assert_core_dto(
        "TrackListeningStats",
        serde_json::to_value(TrackListeningStats {
            track_id: "trk-1".into(),
            play_count: 4,
            complete_count: 3,
            skip_count: 0,
            total_listened_ms: 960_000,
            first_played_at: Some(1_700_000_000),
            last_played_at: Some(1_720_000_000),
            loved: true,
            dismissed: false,
            snoozed_until: Some(1_730_000_000),
        })
        .unwrap(),
    );
    let sample_pick = DiscoverTrackPick {
        track: sample_track(),
        score: 3.75,
        reasons: vec!["Same label: Blue Note".into()],
        play_count: 0,
        last_played_at: Some(1_700_000_000),
        loved: false,
        bpm: Some(118.0),
        dynamic_range_db: Some(12.5),
    };
    assert_core_dto(
        "DiscoverTrackPick",
        serde_json::to_value(&sample_pick).unwrap(),
    );
    let sample_album_pick = DiscoverAlbumPick {
        album: sample_album(),
        score: 2.9,
        reasons: vec!["Untouched album (5 tracks)".into()],
        unplayed_track_count: 5,
        last_played_at: Some(1_700_000_000),
    };
    assert_core_dto(
        "DiscoverAlbumPick",
        serde_json::to_value(&sample_album_pick).unwrap(),
    );
    let sample_artist_pick = DiscoverArtistPick {
        artist: sample_artist(),
        score: 2.4,
        reasons: vec!["Quiet for 6 months".into()],
        unplayed_album_count: 2,
        last_played_at: Some(1_700_000_000),
    };
    assert_core_dto(
        "DiscoverArtistPick",
        serde_json::to_value(&sample_artist_pick).unwrap(),
    );
    let sample_spotlight = DiscoverSpotlight {
        title: "Label Spotlight: Blue Note".into(),
        subtitle: "12 tracks (9 unplayed)".into(),
        tracks: vec![sample_pick.clone()],
    };
    assert_core_dto(
        "DiscoverSpotlight",
        serde_json::to_value(&sample_spotlight).unwrap(),
    );
    let sample_mix = DiscoverMix {
        lens: DiscoverLens::HiddenGems,
        title: "Hidden Gems".into(),
        description: "Unplayed tracks connected to your favorites.".into(),
        tracks: vec![sample_pick],
    };
    assert_core_dto("DiscoverMix", serde_json::to_value(&sample_mix).unwrap());
    let sample_telem = DiscoverTelemetrySummary {
        total_plays: 120,
        unique_tracks_played: 45,
        unplayed_tracks: 200,
        analyzed_tracks: 180,
        total_tracks: 245,
        audio_analysis_enabled: true,
        audio_analysis_in_progress: false,
        listenbrainz_enabled: false,
        listenbrainz_cached_artists: 0,
        notice: Some("Ready".into()),
    };
    assert_core_dto(
        "DiscoverTelemetrySummary",
        serde_json::to_value(&sample_telem).unwrap(),
    );
    let sample_plugin_item = PluginDiscoverItem {
        provider_id: "org.resonance.discover.mastodon".into(),
        provider_name: "Mastodon Music Discovery".into(),
        artist: "Miles Davis".into(),
        title: Some("So What".into()),
        album: Some("Kind of Blue".into()),
        reason: Some("Now playing on #NowPlaying".into()),
        author: Some("@jazzfan@mastodon.social".into()),
        source_url: Some("https://mastodon.social/@jazzfan/12345".into()),
        media_id: Some("media-1".into()),
        matched_artist_id: Some("art-1".into()),
        matched_album_id: Some("alb-1".into()),
        matched_track_id: Some("trk-1".into()),
        matched_artwork_id: Some("artwork-1".into()),
    };
    assert_core_dto(
        "PluginDiscoverItem",
        serde_json::to_value(&sample_plugin_item).unwrap(),
    );
    let sample_plugin_shelf = PluginDiscoverShelf {
        provider_id: "org.resonance.discover.mastodon".into(),
        provider_name: "Mastodon Music Discovery".into(),
        title: "Fediverse (#NowPlaying)".into(),
        subtitle: Some("Recent music mentions from mastodon.social".into()),
        items: vec![sample_plugin_item],
    };
    assert_core_dto(
        "PluginDiscoverShelf",
        serde_json::to_value(&sample_plugin_shelf).unwrap(),
    );
    assert_core_dto(
        "DiscoverOverview",
        serde_json::to_value(DiscoverOverview {
            generated_at: 1_766_700_000,
            seed: 42,
            active_lens: DiscoverLens::HiddenGems,
            mix: sample_mix,
            forgotten_albums: vec![sample_album_pick],
            rediscover_artists: vec![sample_artist_pick],
            spotlight: Some(sample_spotlight),
            telemetry_summary: sample_telem,
            plugin_shelves: vec![sample_plugin_shelf],
        })
        .unwrap(),
    );
    assert_core_dto(
        "DiscoverFeedbackRequest",
        serde_json::to_value(DiscoverFeedbackRequest {
            track_id: "trk-1".into(),
            action: DiscoverFeedbackAction::Snooze,
            snooze_days: Some(30),
        })
        .unwrap(),
    );
    assert_core_dto(
        "SaveDiscoverPlaylistRequest",
        serde_json::to_value(SaveDiscoverPlaylistRequest {
            name: "Hidden Gems".into(),
            description: Some("Saved from Discover".into()),
            track_ids: vec!["trk-1".into()],
        })
        .unwrap(),
    );
    assert_core_dto(
        "AnalyzeAudioPayload",
        serde_json::to_value(AnalyzeAudioPayload {
            force: false,
            track_ids: Some(vec!["trk-1".into()]),
        })
        .unwrap(),
    );
    assert_core_dto(
        "AudioAnalysisStatus",
        serde_json::to_value(AudioAnalysisStatus {
            in_progress: false,
            analyzed_tracks: 10,
            pending_tracks: 2,
            total_tracks: 12,
            current_track: Some("So What".into()),
            last_run_at: Some(1_766_700_000),
        })
        .unwrap(),
    );
    assert_core_dto(
        "AudioAnalysisReport",
        serde_json::to_value(AudioAnalysisReport {
            analyzed_tracks: 10,
            skipped_cached: 2,
            skipped_remote: 1,
            failed_tracks: 0,
            duration_ms: 420,
        })
        .unwrap(),
    );
    assert_core_dto(
        "FactoryResetRequest",
        serde_json::to_value(FactoryResetRequest { confirm: true }).unwrap(),
    );
    assert_core_dto(
        "FactoryResetReport",
        serde_json::to_value(FactoryResetReport {
            cleared_tracks: 120,
            cleared_playlists: 4,
            uninstalled_plugins: 2,
            unmounted_shares: 1,
            removed_artwork_files: 18,
            removed_config_file: true,
            removed_paths: vec!["/home/user/.config/resonance/config.toml".into()],
        })
        .unwrap(),
    );

    // NAS Shares (also guarantee secrets are never serialized on NetworkShare)
    let share_val = serde_json::to_value(sample_network_share()).unwrap();
    assert!(share_val.get("password").is_none());
    assert_core_dto("NetworkShare", share_val);
    assert_core_dto(
        "CreateNetworkShareRequest",
        serde_json::to_value(CreateNetworkShareRequest {
            name: "NAS".into(),
            protocol: NetworkShareProtocol::Smb,
            host: "192.168.1.20".into(),
            share_path: "music".into(),
            mount_point: Some("/tmp/m".into()),
            authenticated: true,
            username: Some("u".into()),
            password: Some("p".into()),
            domain: Some("WORKGROUP".into()),
            read_only: true,
            protocol_version: Some("3.1.1".into()),
            nfs_security: Some(NfsSecurity::Sys),
            extra_options: Some("noserverino".into()),
            auto_mount: true,
            mount_now: true,
        })
        .unwrap(),
    );
    assert_core_dto(
        "ShareActionResponse",
        serde_json::to_value(ShareActionResponse {
            share: sample_network_share(),
            scan_report: Some(sample_scan_report()),
        })
        .unwrap(),
    );
    assert_core_dto(
        "ShareTestResult",
        serde_json::to_value(ShareTestResult {
            reachable: true,
            mounted: true,
            protocol: NetworkShareProtocol::Smb,
            remote_source: "//192.168.1.20/music".into(),
            message: "ok".into(),
        })
        .unwrap(),
    );

    // Devices, Zones, Groups & Playback Payloads
    assert_core_dto(
        "DeviceCapabilities",
        serde_json::to_value(sample_capabilities()).unwrap(),
    );
    assert_core_dto(
        "DiscoveredDevice",
        serde_json::to_value(sample_device()).unwrap(),
    );
    assert_core_dto(
        "ManualDevicePayload",
        serde_json::to_value(ManualDevicePayload {
            description_url: "bridge://192.168.1.50:8766".into(),
        })
        .unwrap(),
    );
    assert_core_dto(
        "QueueItem",
        serde_json::to_value(QueueItem {
            id: "qi-1".into(),
            track: sample_track(),
            added_at: 1_766_700_000,
            auto_queued: true,
            auto_reason: Some("Acoustic match · 118 BPM · DR 11 dB".into()),
        })
        .unwrap(),
    );
    assert_core_dto(
        "PlaybackState",
        serde_json::to_value(sample_playback_state()).unwrap(),
    );
    assert_core_dto(
        "AutoplayPayload",
        serde_json::to_value(resonance_server::api::AutoplayPayload { autoplay: true }).unwrap(),
    );
    assert_core_dto(
        "AutoplayRecommendationsRequest",
        serde_json::to_value(resonance_core::AutoplayRecommendationsRequest::default()).unwrap(),
    );
    assert_core_dto(
        "AutoplayRecommendationsResponse",
        serde_json::to_value(resonance_core::AutoplayRecommendationsResponse {
            seed: 42,
            tracks: Vec::new(),
        })
        .unwrap(),
    );
    assert_core_dto(
        "GroupMemberSyncInfo",
        serde_json::to_value(sample_zone_group_info().members.remove(0)).unwrap(),
    );
    assert_core_dto(
        "ZoneGroupInfo",
        serde_json::to_value(sample_zone_group_info()).unwrap(),
    );
    assert_core_dto("Zone", serde_json::to_value(sample_zone()).unwrap());
    let mut offsets = HashMap::new();
    offsets.insert("zone-2".into(), -15);
    assert_core_dto(
        "CreateZoneGroupRequest",
        serde_json::to_value(CreateZoneGroupRequest {
            name: "Whole Home".into(),
            member_zone_ids: vec!["zone-1".into(), "zone-2".into()],
            member_offsets_ms: offsets.clone(),
        })
        .unwrap(),
    );
    assert_core_dto(
        "UpdateZoneGroupRequest",
        serde_json::to_value(UpdateZoneGroupRequest {
            name: Some("Updated".into()),
            member_zone_ids: Some(vec!["zone-1".into(), "zone-2".into()]),
            member_offsets_ms: Some(offsets),
        })
        .unwrap(),
    );
    assert_core_dto(
        "SetMemberSyncOffsetRequest",
        serde_json::to_value(SetMemberSyncOffsetRequest { offset_ms: -25 }).unwrap(),
    );
    assert_core_dto(
        "PlayTracksPayload",
        serde_json::to_value(PlayTracksPayload {
            track_ids: vec!["trk-1".into()],
            start_index: 0,
        })
        .unwrap(),
    );
    assert_core_dto(
        "PlayAlbumPayload",
        serde_json::to_value(PlayAlbumPayload {
            album_id: "alb-1".into(),
            start_index: 0,
        })
        .unwrap(),
    );
    assert_core_dto(
        "EnqueuePayload",
        serde_json::to_value(EnqueuePayload {
            track_ids: vec!["trk-1".into()],
            play_next: false,
        })
        .unwrap(),
    );
    assert_core_dto(
        "JumpPayload",
        serde_json::to_value(JumpPayload { index: 0 }).unwrap(),
    );
    assert_core_dto(
        "SeekPayload",
        serde_json::to_value(SeekPayload {
            position_ms: 30_000,
        })
        .unwrap(),
    );
    assert_core_dto(
        "VolumePayload",
        serde_json::to_value(VolumePayload { volume: 75 }).unwrap(),
    );
    assert_core_dto(
        "MutePayload",
        serde_json::to_value(MutePayload { muted: false }).unwrap(),
    );
    assert_core_dto(
        "RepeatPayload",
        serde_json::to_value(RepeatPayload {
            mode: RepeatMode::Queue,
        })
        .unwrap(),
    );
    assert_core_dto(
        "ShufflePayload",
        serde_json::to_value(ShufflePayload { shuffle: true }).unwrap(),
    );

    // Isolated Plugin Manager & Bit-Perfect Mode DTOs
    assert_core_dto(
        "PluginSettingOption",
        serde_json::to_value(sample_plugin_setting_option()).unwrap(),
    );
    assert_core_dto(
        "PluginSettingSchema",
        serde_json::to_value(sample_plugin_setting_schema()).unwrap(),
    );
    assert_core_dto(
        "PluginPermissions",
        serde_json::to_value(sample_plugin_permissions()).unwrap(),
    );
    assert_core_dto(
        "PluginInfo",
        serde_json::to_value(sample_plugin_info()).unwrap(),
    );
    assert_core_dto(
        "PluginManagerStatus",
        serde_json::to_value(PluginManagerStatus {
            strict_bit_perfect_mode: true,
            signal_path_bit_perfect: true,
            active_bit_perfect_blocking_plugins: vec![],
            plugins: vec![sample_plugin_info()],
        })
        .unwrap(),
    );
    assert_core_dto(
        "InstallPluginRequest",
        serde_json::to_value(InstallPluginRequest {
            file_path: Some("/tmp/example.rplugin".into()),
            filename: Some("example.rplugin".into()),
            archive_base64: None,
            enable: false,
        })
        .unwrap(),
    );
    assert_core_dto(
        "EnablePluginRequest",
        serde_json::to_value(EnablePluginRequest {
            allow_non_bit_perfect: true,
        })
        .unwrap(),
    );
    let mut sample_settings_map = serde_json::Map::new();
    sample_settings_map.insert("volume".into(), json!(75));
    assert_core_dto(
        "UpdatePluginSettingsRequest",
        serde_json::to_value(UpdatePluginSettingsRequest {
            settings: sample_settings_map,
            priority: Some(50),
        })
        .unwrap(),
    );
    assert_core_dto(
        "BitPerfectModeRequest",
        serde_json::to_value(BitPerfectModeRequest { enabled: true }).unwrap(),
    );
    assert_core_dto(
        "BitPerfectModeResponse",
        serde_json::to_value(BitPerfectModeResponse {
            strict_bit_perfect_mode: true,
            disabled_plugin_ids: vec!["org.resonance.dsp.software-volume".into()],
            disabled_plugin_names: vec!["Software Volume & Balance".into()],
        })
        .unwrap(),
    );
    assert_core_dto(
        "PluginSourceTestResult",
        serde_json::to_value(PluginSourceTestResult {
            ok: true,
            message: "Connected".into(),
            account: Some("user@example.org".into()),
        })
        .unwrap(),
    );
    assert_core_dto(
        "PluginSourceSyncRequest",
        serde_json::to_value(PluginSourceSyncRequest {
            mode: PluginSourceSyncMode::Incremental,
        })
        .unwrap(),
    );
    let sample_sync_report = PluginSourceSyncReport {
        plugin_id: "org.example.source".into(),
        plugin_name: "Example Source".into(),
        mode: PluginSourceSyncMode::Incremental,
        synced_tracks: 12,
        new_tracks: 10,
        updated_tracks: 2,
        skipped_tracks: 40,
        removed_tracks: 0,
        synced_albums: 2,
        synced_artists: 1,
        duration_ms: 450,
        cancelled: false,
        errors: vec![],
    };
    assert_core_dto(
        "PluginSourceSyncReport",
        serde_json::to_value(sample_sync_report.clone()).unwrap(),
    );
    assert_core_dto(
        "PluginSourceSyncStatus",
        serde_json::to_value(PluginSourceSyncStatus {
            plugin_id: "org.example.source".into(),
            plugin_name: "Example Source".into(),
            state: PluginSourceSyncState::Completed,
            mode: PluginSourceSyncMode::Incremental,
            pages_fetched: 3,
            tracks_scanned: 52,
            new_tracks: 10,
            updated_tracks: 2,
            skipped_tracks: 40,
            removed_tracks: 0,
            current_item: Some("Miles Davis — Kind of Blue".into()),
            started_at: Some(1_700_000_000),
            finished_at: Some(1_700_000_001),
            elapsed_ms: 450,
            last_error: Some("transient warning".into()),
            last_report: Some(sample_sync_report),
        })
        .unwrap(),
    );
    let sample_source_track = PluginSourceTrack {
        external_id: "trk-1".into(),
        title: "So What".into(),
        artist: "Miles Davis".into(),
        album: "Kind of Blue".into(),
        track_number: Some(1),
        disc_number: Some(1),
        duration_ms: 562_000,
        year: Some(1959),
        genre: Some("Jazz".into()),
        codec: AudioCodec::Flac,
        sample_rate: 96_000,
        bit_depth: 24,
        channels: 2,
        file_size_bytes: 50_000_000,
        artwork_url: None,
    };
    assert_core_dto(
        "PluginSourceTrack",
        serde_json::to_value(sample_source_track.clone()).unwrap(),
    );
    assert_core_dto(
        "PluginSourceSearchResult",
        serde_json::to_value(PluginSourceSearchResult {
            plugin_id: "org.example.source".into(),
            query: "So What".into(),
            tracks: vec![sample_source_track],
        })
        .unwrap(),
    );
    let sample_tel = DspTelemetry {
        processing_speed_x: 48.2,
        clipped_samples: 0,
        peak_dbfs: -1.2,
    };
    assert_core_dto("DspTelemetry", serde_json::to_value(sample_tel.clone()).unwrap());
    let sample_blob = PluginBlobInfo {
        key: "ir_file".into(),
        filename: "room_48k.wav".into(),
        byte_len: 16384,
        updated_at: 1_766_700_000,
    };
    assert_core_dto("PluginBlobInfo", serde_json::to_value(sample_blob.clone()).unwrap());
    let sample_zone_inst = ZoneDspInstanceInfo {
        instance_id: "dsp-1234".into(),
        zone_id: "alsa:hw:1,0".into(),
        plugin_id: "org.resonance.dsp.convolution".into(),
        plugin_name: "FIR Convolution Engine".into(),
        label: "Living Room IR".into(),
        enabled: true,
        position: 0,
        settings_schema: vec![],
        ui: Some(PluginUiSchema {
            title: Some("Living Room IR".into()),
            elements: vec![PluginUiElement::Text {
                content: "Room correction active".into(),
                tone: PluginUiTone::Info,
            }],
        }),
        settings: serde_json::Map::new(),
        configured_secrets: vec![],
        uploaded_blobs: vec![sample_blob],
        status: PluginStatus::Active,
        fault_count: 0,
        last_error: None,
    };
    assert_core_dto(
        "ZoneDspInstanceInfo",
        serde_json::to_value(sample_zone_inst.clone()).unwrap(),
    );
    assert_core_dto(
        "ZoneDspChainStatus",
        serde_json::to_value(ZoneDspChainStatus {
            zone_id: "alsa:hw:1,0".into(),
            bit_perfect_mode: false,
            signal_path_bit_perfect: false,
            instances: vec![sample_zone_inst],
            telemetry: Some(sample_tel),
        })
        .unwrap(),
    );
    assert_core_dto(
        "AddZoneDspInstanceRequest",
        serde_json::to_value(AddZoneDspInstanceRequest {
            plugin_id: "org.resonance.dsp.upsampler".into(),
            label: Some("2x SRC".into()),
            enabled: true,
            settings: serde_json::Map::new(),
            allow_non_bit_perfect: true,
        })
        .unwrap(),
    );
    assert_core_dto(
        "UpdateZoneDspInstanceRequest",
        serde_json::to_value(UpdateZoneDspInstanceRequest {
            label: Some("Room Filter".into()),
            enabled: Some(true),
            settings: Some(serde_json::Map::new()),
            allow_non_bit_perfect: true,
        })
        .unwrap(),
    );
    assert_core_dto(
        "ReorderZoneDspRequest",
        serde_json::to_value(ReorderZoneDspRequest {
            instance_ids: vec!["dsp-2".into(), "dsp-1".into()],
        })
        .unwrap(),
    );
    assert_core_dto(
        "UploadPluginBlobRequest",
        serde_json::to_value(UploadPluginBlobRequest {
            filename: "room_48k.wav".into(),
            data_base64: "UklGRg==".into(),
        })
        .unwrap(),
    );

    // Declarative Plugin UI & Interactive Curve Canvas DTOs
    let sample_handle_binding = PluginCurveHandleBinding {
        id: "b1".into(),
        label: "1".into(),
        color: "#38BDF8".into(),
        x_key: "b1_freq".into(),
        y_key: "b1_gain".into(),
        z_key: Some("b1_q".into()),
        enabled_key: Some("b1_enabled".into()),
    };
    assert_core_dto(
        "PluginCurveHandleBinding",
        serde_json::to_value(sample_handle_binding.clone()).unwrap(),
    );
    let sample_ui_action = PluginUiAction {
        id: "auto_headroom".into(),
        label: "Auto Headroom".into(),
        description: Some("Prevent clipping".into()),
        style: PluginUiActionStyle::Primary,
        accepts_text_input: false,
        input_placeholder: None,
    };
    assert_core_dto(
        "PluginUiAction",
        serde_json::to_value(sample_ui_action.clone()).unwrap(),
    );
    let sample_col = PluginUiTableColumn {
        label: "Frequency".into(),
        width_weight: Some(1.5),
    };
    assert_core_dto(
        "PluginUiTableColumn",
        serde_json::to_value(sample_col.clone()).unwrap(),
    );
    let sample_row = PluginUiTableRow {
        label: "1".into(),
        color: Some("#F43F5E".into()),
        setting_keys: vec!["b1_freq".into(), "b1_gain".into()],
    };
    assert_core_dto(
        "PluginUiTableRow",
        serde_json::to_value(sample_row.clone()).unwrap(),
    );
    let sample_el = PluginUiElement::CurvePlot {
        id: "eq_response".into(),
        label: "Frequency Response".into(),
        x_min: 20.0,
        x_max: 20000.0,
        x_unit: "Hz".into(),
        x_log: true,
        y_min: -20.0,
        y_max: 20.0,
        y_unit: "dB".into(),
        height_px: Some(230),
        show_zero_line: true,
        handles: vec![sample_handle_binding],
    };
    assert_core_dto(
        "PluginUiElement",
        serde_json::to_value(sample_el.clone()).unwrap(),
    );
    assert_core_dto(
        "PluginUiSchema",
        serde_json::to_value(PluginUiSchema {
            title: Some("10-Band Parametric Equalizer".into()),
            elements: vec![sample_el],
        })
        .unwrap(),
    );
    let sample_series = PluginCurveSeries {
        id: "combined".into(),
        label: "Combined Response".into(),
        color: "#38BDF8".into(),
        stroke_width: 2.5,
        dashed: false,
        fill_opacity: 0.16,
        points: vec![[20.0, 0.0], [1000.0, 6.0], [20000.0, 0.0]],
    };
    assert_core_dto(
        "PluginCurveSeries",
        serde_json::to_value(sample_series.clone()).unwrap(),
    );
    let sample_handle_pt = PluginCurveHandlePoint {
        id: "b1".into(),
        label: "1".into(),
        color: "#F43F5E".into(),
        x: 1000.0,
        y: 6.0,
        z: Some(1.41),
        enabled: true,
    };
    assert_core_dto(
        "PluginCurveHandlePoint",
        serde_json::to_value(sample_handle_pt.clone()).unwrap(),
    );
    let sample_curve_data = PluginUiCurveData {
        plot_id: "eq_response".into(),
        curves: vec![sample_series],
        handles: vec![sample_handle_pt],
        summary_badges: vec!["Preamp: 0.00 dB".into()],
    };
    assert_core_dto(
        "PluginUiCurveData",
        serde_json::to_value(sample_curve_data.clone()).unwrap(),
    );
    assert_core_dto(
        "PluginUiEvaluateRequest",
        serde_json::to_value(PluginUiEvaluateRequest {
            settings: Some(serde_json::Map::new()),
            sample_rate: Some(48_000),
        })
        .unwrap(),
    );
    assert_core_dto(
        "PluginUiEvaluateResponse",
        serde_json::to_value(PluginUiEvaluateResponse {
            plugin_id: "org.resonance.dsp.parametric-eq".into(),
            zone_id: Some("alsa:hw:1,0".into()),
            instance_id: Some("dsp-1234".into()),
            plots: vec![sample_curve_data],
        })
        .unwrap(),
    );
    assert_core_dto(
        "PluginUiActionRequest",
        serde_json::to_value(PluginUiActionRequest {
            action_id: "auto_headroom".into(),
            input_text: None,
        })
        .unwrap(),
    );
    assert_core_dto(
        "PluginUiActionResponse",
        serde_json::to_value(PluginUiActionResponse {
            ok: true,
            message: "Auto Headroom applied".into(),
            updated_settings: serde_json::Map::new(),
        })
        .unwrap(),
    );
    let sample_playlist = Playlist {
        id: "pl-1".into(),
        name: "Late Night Mix".into(),
        description: Some("Local + Subsonic + Plex".into()),
        source: Some("m3u".into()),
        external_id: None,
        track_count: 1,
        total_duration_ms: 562_000,
        artwork_id: Some("art-1".into()),
        created_at: 1_766_700_000,
        updated_at: 1_766_700_000,
    };
    let sample_playlist_item = PlaylistItem {
        item_id: "pli-1".into(),
        position: 0,
        added_at: 1_766_700_000,
        track: sample_track(),
    };
    assert_core_dto("Playlist", serde_json::to_value(sample_playlist.clone()).unwrap());
    assert_core_dto(
        "PlaylistItem",
        serde_json::to_value(sample_playlist_item.clone()).unwrap(),
    );
    assert_core_dto(
        "PlaylistDetail",
        serde_json::to_value(PlaylistDetail {
            playlist: sample_playlist.clone(),
            items: vec![sample_playlist_item],
        })
        .unwrap(),
    );
    assert_core_dto(
        "CreatePlaylistRequest",
        serde_json::to_value(CreatePlaylistRequest {
            name: "Late Night Mix".into(),
            description: Some("Notes".into()),
            track_ids: vec!["trk-1".into()],
        })
        .unwrap(),
    );
    assert_core_dto(
        "UpdatePlaylistRequest",
        serde_json::to_value(UpdatePlaylistRequest {
            name: Some("Updated Mix".into()),
            description: Some("Updated notes".into()),
        })
        .unwrap(),
    );
    assert_core_dto(
        "AddPlaylistTracksRequest",
        serde_json::to_value(AddPlaylistTracksRequest {
            track_ids: vec!["trk-1".into()],
            album_id: None,
            from_zone_id: None,
            position: Some(0),
        })
        .unwrap(),
    );
    assert_core_dto(
        "ReorderPlaylistRequest",
        serde_json::to_value(ReorderPlaylistRequest {
            item_ids: vec!["pli-1".into()],
        })
        .unwrap(),
    );
    assert_core_dto(
        "ImportM3uPlaylistRequest",
        serde_json::to_value(ImportM3uPlaylistRequest {
            name: Some("Imported Mix".into()),
            description: None,
            content: "#EXTM3U\n/srv/music/a.flac\n".into(),
            playlist_id: None,
        })
        .unwrap(),
    );
    assert_core_dto(
        "RemotePlaylistSummary",
        serde_json::to_value(RemotePlaylistSummary {
            external_id: "rem-pl-1".into(),
            name: "Favorites".into(),
            description: Some("Remote favorites".into()),
            track_count: 10,
            duration_ms: Some(2_400_000),
        })
        .unwrap(),
    );
    assert_core_dto(
        "ImportRemotePlaylistRequest",
        serde_json::to_value(ImportRemotePlaylistRequest {
            external_id: "rem-pl-1".into(),
            name: None,
            playlist_id: None,
        })
        .unwrap(),
    );
    assert_core_dto(
        "PlaylistImportReport",
        serde_json::to_value(PlaylistImportReport {
            playlist: sample_playlist,
            imported_tracks: 1,
            skipped_entries: 0,
            unmatched_entries: vec![],
        })
        .unwrap(),
    );
    assert_core_dto(
        "PlayPlaylistPayload",
        serde_json::to_value(PlayPlaylistPayload {
            playlist_id: "pl-1".into(),
            start_index: 0,
            shuffle: false,
        })
        .unwrap(),
    );

    checked_core.insert("DiscoverLens");
    checked_core.insert("DiscoverFeedbackAction");

    // Ensure zero untested / stale schemas remain in docs/api/openapi.json
    let all_core_schemas: BTreeSet<&str> = core["components"]["schemas"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        checked_core, all_core_schemas,
        "Untested or stale schemas in docs/api/openapi.json: {:?}",
        all_core_schemas.difference(&checked_core).collect::<Vec<_>>()
    );

    // Bridge DTOs: validate every single schema in docs/api/bridge-openapi.json
    let mut checked_bridge: BTreeSet<&'static str> = BTreeSet::new();
    let mut assert_bridge_dto = |schema_name: &'static str, value: Value| {
        checked_bridge.insert(schema_name);
        let schema = &bridge["components"]["schemas"][schema_name];
        assert!(
            schema.is_object(),
            "Bridge OpenAPI missing schema `{schema_name}`"
        );
        validate_value_against_schema(schema_name, &value, schema, &bridge, &core, true)
            .unwrap_or_else(|e| panic!("Bridge DTO contract violation: {e}"));
    };

    assert_bridge_dto(
        "BridgeInfoResponse",
        serde_json::to_value(BridgeInfoResponse {
            bridge_id: "rb-pi".into(),
            name: "Living Room Pi".into(),
            version: "0.1.0".into(),
            api_version: resonance_core::BRIDGE_API_VERSION,
            platform: "linux/aarch64".into(),
            device_count: 1,
            rasp_clock_port: 8766,
            rasp_audio_port: 8768,
        })
        .unwrap(),
    );
    assert_bridge_dto(
        "BridgeDeviceInfo",
        serde_json::to_value(BridgeDeviceInfo {
            id: "alsa-hw-1,0".into(),
            name: "USB DAC".into(),
            hw_device_path: "hw:1,0".into(),
            manufacturer: Some("Topping".into()),
            model: Some("D90 III".into()),
            capabilities: sample_capabilities(),
        })
        .unwrap(),
    );
    assert_bridge_dto(
        "BridgeStateResponse",
        serde_json::to_value(BridgeStateResponse {
            status: PlaybackStatus::Playing,
            position_ms: 15_000,
            duration_ms: 562_000,
            hw_delay_ms: 18,
            meters: sample_meters(),
            signal_path: Some(sample_signal_path()),
        })
        .unwrap(),
    );
    assert_bridge_dto(
        "BridgeErrorBody",
        serde_json::to_value(BridgeErrorBody {
            error: "blocked".into(),
            bit_perfect_blocked: true,
        })
        .unwrap(),
    );

    let all_bridge_schemas: BTreeSet<&str> = bridge["components"]["schemas"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        checked_bridge, all_bridge_schemas,
        "Untested or stale schemas in docs/api/bridge-openapi.json: {:?}",
        all_bridge_schemas
            .difference(&checked_bridge)
            .collect::<Vec<_>>()
    );
}

// =============================================================================
// WebSocket ServerEvent Wire Tags & Payload Fields vs WEBSOCKET_EVENTS.md
// =============================================================================

#[test]
fn contract_6_websocket_server_events_exhaustive_and_documented() {
    let ws_doc =
        std::fs::read_to_string(workspace_root().join("docs/api/WEBSOCKET_EVENTS.md")).unwrap();

    let all_events = vec![
        ServerEvent::LibraryScanStarted {
            folders: vec!["/srv/music".into()],
        },
        ServerEvent::LibraryScanProgress {
            scanned_files: 10,
            current_path: "/srv/music/a.flac".into(),
        },
        ServerEvent::LibraryScanCompleted {
            report: sample_scan_report(),
        },
        ServerEvent::DeviceDiscovered {
            device: sample_device(),
        },
        ServerEvent::DeviceUpdated {
            device: sample_device(),
        },
        ServerEvent::DeviceLost {
            device_id: "dev-1".into(),
        },
        ServerEvent::ZoneStateChanged {
            zone_id: "zone-1".into(),
            state: sample_playback_state(),
        },
        ServerEvent::ZoneQueueChanged {
            zone_id: "zone-1".into(),
            items: vec![QueueItem {
                id: "qi-1".into(),
                track: sample_track(),
                added_at: 1_766_700_000,
                auto_queued: false,
                auto_reason: None,
            }],
            current_index: Some(0),
        },
        ServerEvent::TrackPositionChanged {
            zone_id: "zone-1".into(),
            position_ms: 1000,
            duration_ms: 5000,
        },
        ServerEvent::SignalPathChanged {
            zone_id: "zone-1".into(),
            signal_path: sample_signal_path(),
        },
        ServerEvent::BitPerfectBlocked {
            zone_id: "zone-1".into(),
            track_id: "trk-1".into(),
            reason: "rate unsupported".into(),
        },
        ServerEvent::NetworkShareMounted {
            share: sample_network_share(),
        },
        ServerEvent::NetworkShareUnmounted {
            share_id: "share-1".into(),
        },
        ServerEvent::NetworkShareError {
            share_id: "share-1".into(),
            error: "denied".into(),
        },
        ServerEvent::ZoneGroupCreated {
            zone: sample_zone(),
        },
        ServerEvent::ZoneGroupUpdated {
            zone: sample_zone(),
        },
        ServerEvent::ZoneGroupDisbanded {
            group_id: "group-1".into(),
        },
        ServerEvent::PluginInstalled {
            plugin: sample_plugin_info(),
        },
        ServerEvent::PluginUpdated {
            plugin: sample_plugin_info(),
        },
        ServerEvent::PluginUninstalled {
            plugin_id: "org.resonance.dsp.software-volume".into(),
        },
        ServerEvent::PluginFaulted {
            plugin_id: "org.example.faulty-dsp".into(),
            error: "fuel exhausted".into(),
            auto_disabled: true,
        },
        ServerEvent::PluginSourceSyncUpdated {
            status: PluginSourceSyncStatus::idle("org.resonance.source.subsonic", "Subsonic"),
        },
        ServerEvent::BitPerfectModeChanged {
            strict_bit_perfect_mode: true,
            disabled_plugin_ids: vec!["org.resonance.dsp.software-volume".into()],
        },
        ServerEvent::ZoneDspChanged {
            zone_id: "alsa:hw:1,0".into(),
            bit_perfect_mode: false,
            active_stage_names: vec!["Living Room Convolution".into()],
        },
        ServerEvent::PlaylistCreated {
            playlist: Playlist {
                id: "pl-1".into(),
                name: "Late Night Mix".into(),
                description: Some("Local + Subsonic + Plex".into()),
                source: None,
                external_id: None,
                track_count: 1,
                total_duration_ms: 562_000,
                artwork_id: None,
                created_at: 1_766_700_000,
                updated_at: 1_766_700_000,
            },
        },
        ServerEvent::PlaylistUpdated {
            playlist: Playlist {
                id: "pl-1".into(),
                name: "Late Night Mix".into(),
                description: None,
                source: None,
                external_id: None,
                track_count: 2,
                total_duration_ms: 900_000,
                artwork_id: None,
                created_at: 1_766_700_000,
                updated_at: 1_766_700_100,
            },
        },
        ServerEvent::PlaylistDeleted {
            playlist_id: "pl-1".into(),
        },
        ServerEvent::EventsLagged { skipped: 42 },
    ];

    let mut seen_types: BTreeSet<&str> = BTreeSet::new();
    for ev in &all_events {
        let expected_type = ev.wire_type();
        let val = serde_json::to_value(ev).unwrap();
        let obj = val.as_object().unwrap();
        assert_eq!(
            obj.get("type").and_then(Value::as_str),
            Some(expected_type),
            "ServerEvent::wire_type() disagreed with serde serialization"
        );
        seen_types.insert(expected_type);

        // Verify event header & `"type"` + every top-level field key appears in WEBSOCKET_EVENTS.md
        assert!(
            ws_doc.contains(&format!("#### `{expected_type}`")),
            "Missing section heading `#### \\`{expected_type}\\`` in docs/api/WEBSOCKET_EVENTS.md"
        );
        assert!(
            ws_doc.contains(&format!("\"type\": \"{expected_type}\"")),
            "Missing JSON example for `{expected_type}` in docs/api/WEBSOCKET_EVENTS.md"
        );
        for key in obj.keys() {
            assert!(
                ws_doc.contains(&format!("\"{key}\":")),
                "Field `{key}` of ServerEvent `{expected_type}` is missing from docs/api/WEBSOCKET_EVENTS.md"
            );
        }
    }

    let registered: BTreeSet<&str> = ServerEvent::ALL_WIRE_TYPES.iter().copied().collect();
    assert_eq!(
        seen_types, registered,
        "ServerEvent::ALL_WIRE_TYPES out of sync with contract_6!"
    );
}

// =============================================================================
// Live Wire Conformance Against OpenAPI Response Schemas
// =============================================================================

#[tokio::test]
async fn contract_7_live_http_endpoints_conform_to_openapi_schemas() {
    let core = load_spec_json("docs/api/openapi.json");
    let bridge = load_spec_json("docs/api/bridge-openapi.json");
    let core_yaml_disk =
        std::fs::read_to_string(workspace_root().join("docs/api/openapi.yaml")).unwrap();
    let core_json_disk =
        std::fs::read_to_string(workspace_root().join("docs/api/openapi.json")).unwrap();
    let bridge_yaml_disk =
        std::fs::read_to_string(workspace_root().join("docs/api/bridge-openapi.yaml")).unwrap();
    let bridge_json_disk =
        std::fs::read_to_string(workspace_root().join("docs/api/bridge-openapi.json")).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("contract_live.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = Vec::new();
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;

    let running = start_server(cfg).await.unwrap();
    let http = reqwest::Client::new();

    // Validate live JSON responses against their declared OpenAPI 200 schemas
    for path in [
        "/api/v1/health",
        "/api/v1/stats",
        "/api/v1/albums",
        "/api/v1/albums/recent",
        "/api/v1/artists",
        "/api/v1/tracks",
        "/api/v1/playlists",
        "/api/v1/zones",
        "/api/v1/devices",
        "/api/v1/settings/metadata",
        "/api/v1/metadata/status",
        "/api/v1/settings/discover",
        "/api/v1/discover",
        "/api/v1/discover/analyze-audio/status",
        "/api/v1/plugins",
        "/api/v1/shares",
        "/api/v1/folders",
        "/api/v1/scan/status",
    ] {
        let resp = http
            .get(format!("{}{path}", running.local_api_url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "GET {path} failed");
        let is_paginated = matches!(
            path,
            "/api/v1/albums"
                | "/api/v1/artists"
                | "/api/v1/tracks"
                | "/api/v1/playlists"
                | "/api/v1/zones"
                | "/api/v1/devices"
        );
        let total_header = resp
            .headers()
            .get("x-total-count")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body: Value = resp.json().await.unwrap();
        if is_paginated {
            let total = body["total"].as_u64().expect("paginated response must include total");
            assert_eq!(
                total_header.as_deref(),
                Some(total.to_string().as_str()),
                "GET {path} must return matching X-Total-Count header"
            );
        }
        let schema = &core["paths"][path]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"];
        validate_value_against_schema(path, &body, schema, &core, &core, false)
            .unwrap_or_else(|e| panic!("Live response schema violation on GET {path}: {e}"));
    }

    // Exercise recently played flow end-to-end via ResonanceClient & validate POST /played schema
    let client = resonance_client::ResonanceClient::new(&running.local_api_url);
    assert!(
        client.list_recently_played_albums(12).await.unwrap().is_empty(),
        "empty library should report zero recently played albums"
    );
    let played_missing = http
        .post(format!("{}/api/v1/tracks/nonexistent/played", running.local_api_url))
        .send()
        .await
        .unwrap();
    assert_eq!(played_missing.status(), 404);

    // Exercise scan stop, full scan, and per-share scan endpoints against OpenAPI schemas
    let stop_resp = http
        .post(format!("{}/api/v1/scan/stop", running.local_api_url))
        .send()
        .await
        .unwrap();
    assert_eq!(stop_resp.status(), 200);
    let stop_body: Value = stop_resp.json().await.unwrap();
    let stop_schema = &core["paths"]["/api/v1/scan/stop"]["post"]["responses"]["200"]["content"]
        ["application/json"]["schema"];
    validate_value_against_schema("/api/v1/scan/stop", &stop_body, stop_schema, &core, &core, false)
        .unwrap_or_else(|e| panic!("Live response schema violation on POST /api/v1/scan/stop: {e}"));

    let full_scan = client.trigger_full_scan_wait().await.unwrap();
    assert_eq!(full_scan.scanned_files, 0);

    let missing_share_scan = http
        .post(format!("{}/api/v1/shares/nonexistent/scan", running.local_api_url))
        .json(&resonance_core::ScanRequest {
            full: true,
            background: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(missing_share_scan.status(), 404);

    let (track_id, _) = running
        .state
        .db
        .upsert_track(&resonance_db::UpsertTrackInput {
            title: "Recent Contract Track".into(),
            album_title: Some("Recent Contract Album".into()),
            artist_name: Some("Contract Artist".into()),
            album_artist_name: Some("Contract Artist".into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 180_000,
            composer: None,
            genre: None,
            year: Some(2024),
            label: None,
            catalog_number: None,
            codec: resonance_core::AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/recent_contract.flac".into(),
            file_size_bytes: 12_000_000,
            file_modified_at: 1_700_000_000,
            content_hash: None,
            artwork_id: None,
        })
        .await
        .unwrap();

    // Verify paginated SDK helpers return accurate totals & bounds on populated library
    let album_page = client.list_albums_page(None, 1, 0).await.unwrap();
    assert_eq!(album_page.total, 1);
    assert_eq!(album_page.items.len(), 1);
    assert!(!album_page.has_more);
    let artist_page = client.list_artists_page(1, 0).await.unwrap();
    assert_eq!(artist_page.total, 1);
    assert_eq!(artist_page.items.len(), 1);
    let track_page = client.list_tracks_page(1, 0).await.unwrap();
    assert_eq!(track_page.total, 1);
    assert_eq!(track_page.items.len(), 1);

    let played_resp = http
        .post(format!("{}/api/v1/tracks/{track_id}/played", running.local_api_url))
        .send()
        .await
        .unwrap();
    assert_eq!(played_resp.status(), 200);
    let played_body: Value = played_resp.json().await.unwrap();
    let played_schema = &core["paths"]["/api/v1/tracks/{id}/played"]["post"]["responses"]["200"]
        ["content"]["application/json"]["schema"];
    validate_value_against_schema(
        "POST /api/v1/tracks/{id}/played",
        &played_body,
        played_schema,
        &core,
        &core,
        false,
    )
    .unwrap();

    client.mark_track_played(&track_id).await.unwrap();
    let recent_albums = client.list_recently_played_albums(12).await.unwrap();
    assert_eq!(recent_albums.len(), 1);
    assert_eq!(recent_albums[0].title, "Recent Contract Album");

    // Validate live 404 error response conforms to ApiErrorBody (including machine-readable code)
    let err_resp = http
        .get(format!("{}/api/v1/tracks/nonexistent", running.local_api_url))
        .send()
        .await
        .unwrap();
    assert_eq!(err_resp.status(), 404);
    let err_body: Value = err_resp.json().await.unwrap();
    assert_eq!(err_body["code"].as_str(), Some("track_not_found"));
    validate_value_against_schema(
        "404 ApiErrorBody",
        &err_body,
        &core["components"]["schemas"]["ApiErrorBody"],
        &core,
        &core,
        true,
    )
    .unwrap();

    // Validate live embedded OpenAPI spec endpoints (both YAML and JSON)
    for (path, expected_ct, expected_body) in [
        ("/api/v1/openapi.yaml", "application/yaml", &core_yaml_disk),
        ("/api/v1/openapi.json", "application/json", &core_json_disk),
        (
            "/api/v1/bridge-openapi.yaml",
            "application/yaml",
            &bridge_yaml_disk,
        ),
        (
            "/api/v1/bridge-openapi.json",
            "application/json",
            &bridge_json_disk,
        ),
    ] {
        let resp = http
            .get(format!("{}{path}", running.local_api_url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "GET {path} failed");
        assert!(
            resp.headers()
                .get(reqwest::header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .contains(expected_ct)
        );
        assert_eq!(resp.text().await.unwrap(), *expected_body);
    }

    running.shutdown();

    // Boot live Resonance Bridge and validate its live JSON responses against bridge-openapi.json
    let running_bridge = start_bridge_with_backends(
        BridgeConfig {
            bridge_id: "rb-contract".into(),
            name: "Contract Bridge".into(),
            bind_address: "127.0.0.1".into(),
            port: 0,
            auth_token: None,
            enable_mdns: false,
            ..BridgeConfig::default()
        },
        Vec::new(),
    )
    .await
    .unwrap();

    for path in ["/api/v1/info", "/api/v1/devices"] {
        let resp = http
            .get(format!("http://{}{path}", running_bridge.bound_addr))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "Bridge GET {path} failed");
        let body: Value = resp.json().await.unwrap();
        let schema = &bridge["paths"][path]["get"]["responses"]["200"]["content"]
            ["application/json"]["schema"];
        validate_value_against_schema(path, &body, schema, &bridge, &core, false)
            .unwrap_or_else(|e| panic!("Live bridge schema violation on GET {path}: {e}"));
    }

    running_bridge.shutdown();
}
