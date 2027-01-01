//! Hardware-synchronized multi-room group renderer (`ZoneGroupRenderer`).
//!
//! Grouping is strictly limited to hardware clock-locked protocols where every member shares
//! the exact same [`SyncGroupDomain`]:
//! - **RASP (`SyncGroupDomain::Rasp`)**: Local hardware DACs (ALSA, CoreAudio, WASAPI),
//!   desktop client embedded bridges, standalone `resonance-bridge` daemons, and the Volumio 4
//!   plugin coordinated via `RaspGroupCoordinator`.
//! - **Native Ecosystem Hardware Bonding (`SyncGroupDomain::NativeEcosystem`)**: Renderer
//!   protocol plugins whose speakers synchronize directly in hardware (such as Sonos
//!   `AVTransport:1` `x-rincon:` coordinator/follower bonding). Resonance streams once to the
//!   group coordinator, enforces the intersection of all members' capabilities before playback,
//!   and bonds/unbonds followers natively in hardware.
//!
//! Protocols without hardware-locked multi-room sync (OpenHome, UPnP/DLNA, MPD Direct,
//! SlimProto, AirPlay 1, Google Cast) and cross-protocol groups are rejected up front.

use crate::RemoteAudioFetcher;
use crate::rasp_group::RaspGroupCoordinator;
use async_trait::async_trait;
use chrono::Utc;
use futures_util::future::join_all;
use resonance_audio::AudioDspPipeline;
use resonance_core::{
    AudioFormatSpec, AudioMeterSnapshot, BitPerfectPolicy, BitPerfectVerdict, DeviceCapabilities,
    GroupMemberSyncInfo, MAX_SYNC_OFFSET_MS, PlaybackStatus, RendererKind, ResonanceError, Result,
    SignalPath, SignalPathStage, SignalStageStatus, ZoneGroupInfo,
};
use resonance_protocol::{
    PlayableStream, Renderer, RendererTransportSnapshot, SyncGroupDomain, decide_bit_perfect_stream,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

/// Default scheduled start lead time (ms) reported for idle RASP groups before live anchor calibration
/// (matches `MIN_START_LEAD_NS = 200 ms` in `rasp_group.rs`).
const RASP_DEFAULT_SYNC_LEAD_MS: u32 = 200;

#[derive(Clone)]
pub struct GroupMemberEntry {
    pub zone_id: String,
    pub name: String,
    pub renderer: Arc<dyn Renderer>,
    pub sync_offset_ms: i32,
    pub measured_rtt_ms: u32,
    pub measured_drift_ms: i64,
    pub status: PlaybackStatus,
}

#[derive(Debug, Clone, Default)]
struct FollowerVolumeState {
    attenuated: bool,
    volume: Option<u8>,
    muted: bool,
}

struct GroupRuntimeState {
    name: String,
    domain: SyncGroupDomain,
    members: Vec<GroupMemberEntry>,
    capabilities: DeviceCapabilities,
    sync_lead_ms: u32,
    max_drift_ms: u64,
    in_sync: bool,
    last_sync_epoch_ms: Option<i64>,
    group_status: PlaybackStatus,
    native_bonded: bool,
    native_track_title: Option<String>,
    native_forbid_sw_vol: bool,
    follower_volume: HashMap<String, FollowerVolumeState>,
}

struct GroupInner {
    id: String,
    state: RwLock<GroupRuntimeState>,
    rasp: RaspGroupCoordinator,
    last_signal_path: std::sync::RwLock<Option<SignalPath>>,
}

/// Validate that every member supports hardware-locked multi-room synchronization and belongs
/// to the exact same [`SyncGroupDomain`].
pub fn validate_group_sync_domain(members: &[GroupMemberEntry]) -> Result<SyncGroupDomain> {
    if members.len() < 2 {
        return Err(ResonanceError::InvalidArgument(
            "a synchronized zone group requires at least 2 distinct member zones".into(),
        ));
    }

    let mut expected_domain: Option<SyncGroupDomain> = None;
    let first_name = members[0].name.as_str();

    for member in members {
        let Some(domain) = member.renderer.sync_group_domain() else {
            return Err(ResonanceError::InvalidArgument(format!(
                "zone '{}' ({}) does not support hardware-synchronized multi-room grouping. Only RASP endpoints (local DACs, resonance-bridge, or the Volumio plugin) or Sonos speakers can be grouped.",
                member.name,
                member.renderer.kind().display_name()
            )));
        };

        if let Some(ref first_domain) = expected_domain {
            if first_domain != &domain {
                return Err(ResonanceError::InvalidArgument(format!(
                    "cannot group '{}' ({}) with '{}' ({}): all zones in a synchronized group must use the same hardware sync protocol.",
                    first_name,
                    first_domain.display_name(),
                    member.name,
                    domain.display_name()
                )));
            }
        } else {
            expected_domain = Some(domain);
        }
    }

    let domain = expected_domain.expect("members.len() >= 2 checked above");
    if let SyncGroupDomain::NativeEcosystem { ref display_name, .. } = domain {
        if members[0].renderer.native_group_member_id().is_none() {
            return Err(ResonanceError::InvalidArgument(format!(
                "zone '{}' ({display_name}) does not expose a native hardware group coordinator identifier",
                members[0].name
            )));
        }
        for member in members {
            if member.sync_offset_ms != 0 {
                return Err(ResonanceError::InvalidArgument(format!(
                    "{display_name} manages multi-room speaker timing natively in hardware; manual per-member delay offsets are only supported for RASP groups."
                )));
            }
        }
    }

    Ok(domain)
}

/// Composite `Renderer` driving hardware-synchronized multi-room groups via either RASP
/// (`SyncGroupDomain::Rasp`) or native ecosystem hardware bonding (`SyncGroupDomain::NativeEcosystem`).
pub struct ZoneGroupRenderer {
    inner: Arc<GroupInner>,
}

impl ZoneGroupRenderer {
    pub fn new(id: String, name: String, members: Vec<GroupMemberEntry>) -> Result<Self> {
        Self::new_with_services(id, name, members, None, None)
    }

    pub fn new_with_services(
        id: String,
        name: String,
        members: Vec<GroupMemberEntry>,
        remote_fetcher: Option<Arc<dyn RemoteAudioFetcher>>,
        dsp_pipeline: Option<Arc<dyn AudioDspPipeline>>,
    ) -> Result<Self> {
        let domain = validate_group_sync_domain(&members)?;
        let caps_list: Vec<DeviceCapabilities> = members
            .iter()
            .map(|m| m.renderer.capabilities())
            .collect();
        let capabilities = DeviceCapabilities::intersect(&caps_list);
        let sync_lead_ms = match domain {
            SyncGroupDomain::Rasp => RASP_DEFAULT_SYNC_LEAD_MS,
            SyncGroupDomain::NativeEcosystem { .. } => 0,
        };
        let rasp = RaspGroupCoordinator::new(id.clone(), remote_fetcher, dsp_pipeline, None);

        Ok(Self {
            inner: Arc::new(GroupInner {
                id,
                state: RwLock::new(GroupRuntimeState {
                    name,
                    domain,
                    members,
                    capabilities,
                    sync_lead_ms,
                    max_drift_ms: 0,
                    in_sync: true,
                    last_sync_epoch_ms: None,
                    group_status: PlaybackStatus::Stopped,
                    native_bonded: false,
                    native_track_title: None,
                    native_forbid_sw_vol: true,
                    follower_volume: HashMap::new(),
                }),
                rasp,
                last_signal_path: std::sync::RwLock::new(None),
            }),
        })
    }

    /// True when this group operates in the RASP clock domain.
    pub fn is_rasp_enabled(&self) -> bool {
        self.inner
            .state
            .try_read()
            .map(|st| matches!(st.domain, SyncGroupDomain::Rasp))
            .unwrap_or(false)
    }

    /// Hardware sync domain governing this group.
    pub async fn sync_domain(&self) -> SyncGroupDomain {
        self.inner.state.read().await.domain.clone()
    }

    pub async fn group_info(&self) -> ZoneGroupInfo {
        let st = self.inner.state.read().await;
        let leader_zone_id = st
            .members
            .first()
            .map(|m| m.zone_id.clone())
            .unwrap_or_default();
        let members = st
            .members
            .iter()
            .map(|m| GroupMemberSyncInfo {
                zone_id: m.zone_id.clone(),
                name: m.name.clone(),
                renderer_kind: m.renderer.kind(),
                sync_offset_ms: m.sync_offset_ms,
                measured_drift_ms: m.measured_drift_ms,
                measured_rtt_ms: m.measured_rtt_ms,
                status: m.status,
            })
            .collect();

        let mut info = ZoneGroupInfo {
            leader_zone_id,
            members,
            max_drift_ms: st.max_drift_ms,
            in_sync: st.in_sync,
            sync_lead_ms: st.sync_lead_ms,
            last_sync_epoch_ms: st.last_sync_epoch_ms,
        };
        let is_rasp = matches!(st.domain, SyncGroupDomain::Rasp);
        drop(st);
        if is_rasp {
            self.inner.rasp.overlay_group_info(&mut info);
        }
        info
    }

    pub async fn member_zone_ids(&self) -> Vec<String> {
        self.inner
            .state
            .read()
            .await
            .members
            .iter()
            .map(|m| m.zone_id.clone())
            .collect()
    }

    /// Return the group's acoustic speaker-cone playback position without blocking for RASP
    /// groups, or `None` so native ecosystem groups use `PlaybackManager`'s acoustic clock.
    pub fn try_acoustic_position_ms(&self) -> Option<Option<u64>> {
        self.inner.rasp.try_acoustic_position_ms()
    }

    pub async fn member_offsets(&self) -> Vec<(String, i32)> {
        self.inner
            .state
            .read()
            .await
            .members
            .iter()
            .map(|m| (m.zone_id.clone(), m.sync_offset_ms))
            .collect()
    }

    pub async fn current_capabilities(&self) -> DeviceCapabilities {
        let st = self.inner.state.read().await;
        let mut caps = st.capabilities.clone();
        match st.domain {
            SyncGroupDomain::Rasp => {
                caps.supports_gapless = true;
                caps.supports_seek = true;
                caps.supports_hardware_volume = self.inner.rasp.supports_software_volume();
            }
            SyncGroupDomain::NativeEcosystem { .. } => {
                caps.supports_hardware_volume = !st.members.is_empty()
                    && st
                        .members
                        .iter()
                        .all(|m| m.renderer.capabilities().supports_hardware_volume);
            }
        }
        caps
    }

    pub async fn current_name(&self) -> String {
        self.inner.state.read().await.name.clone()
    }

    pub async fn set_name(&self, name: String) {
        self.inner.state.write().await.name = name;
    }

    pub async fn set_member_offset(&self, member_zone_id: &str, offset_ms: i32) -> Result<()> {
        let clamped = offset_ms.clamp(-MAX_SYNC_OFFSET_MS, MAX_SYNC_OFFSET_MS);
        let members_snapshot = {
            let mut st = self.inner.state.write().await;
            if let SyncGroupDomain::NativeEcosystem { ref display_name, .. } = st.domain
                && clamped != 0
            {
                return Err(ResonanceError::InvalidArgument(format!(
                    "{display_name} manages multi-room speaker timing natively in hardware; manual per-member delay offsets are only supported for RASP groups."
                )));
            }
            let member = st
                .members
                .iter_mut()
                .find(|m| m.zone_id == member_zone_id)
                .ok_or_else(|| {
                    ResonanceError::InvalidArgument(format!(
                        "zone '{member_zone_id}' is not a member of group '{}'",
                        self.inner.id
                    ))
                })?;
            member.sync_offset_ms = clamped;
            st.members.clone()
        };
        if self.inner.rasp.is_active() {
            self.inner.rasp.update_member_offsets(&members_snapshot).await;
        }
        Ok(())
    }

    /// Replace group members after validating sync-domain compatibility, releasing any removed
    /// RASP endpoints or native hardware followers cleanly.
    pub async fn replace_members(&self, members: Vec<GroupMemberEntry>) -> Result<()> {
        let new_domain = validate_group_sync_domain(&members)?;
        let (old_domain, old_members, was_bonded) = {
            let st = self.inner.state.read().await;
            (st.domain.clone(), st.members.clone(), st.native_bonded)
        };

        if self.inner.rasp.is_active() {
            self.inner.rasp.stop().await;
        }
        self.inner.rasp.release_unused_targets(&members).await;

        if matches!(old_domain, SyncGroupDomain::NativeEcosystem { .. }) {
            if let Some(coord) = old_members.first() {
                let _ = coord.renderer.stop().await;
            }
            if was_bonded {
                let new_coord_id = members.first().map(|m| m.zone_id.as_str());
                let old_coord_id = old_members.first().map(|m| m.zone_id.as_str());
                let coord_changed = new_coord_id != old_coord_id;
                let unbond_futs = old_members.iter().skip(1).filter_map(|old_f| {
                    let still_member = members.iter().any(|nm| nm.zone_id == old_f.zone_id);
                    if coord_changed || !still_member {
                        let r = Arc::clone(&old_f.renderer);
                        Some(async move {
                            let _ = r.leave_native_group().await;
                        })
                    } else {
                        None
                    }
                });
                join_all(unbond_futs).await;
            }
        }

        let caps_list: Vec<DeviceCapabilities> = members
            .iter()
            .map(|m| m.renderer.capabilities())
            .collect();
        let capabilities = DeviceCapabilities::intersect(&caps_list);
        let sync_lead_ms = match new_domain {
            SyncGroupDomain::Rasp => RASP_DEFAULT_SYNC_LEAD_MS,
            SyncGroupDomain::NativeEcosystem { .. } => 0,
        };

        let mut st = self.inner.state.write().await;
        st.domain = new_domain;
        st.members = members;
        st.capabilities = capabilities;
        st.sync_lead_ms = sync_lead_ms;
        st.max_drift_ms = 0;
        st.in_sync = true;
        st.group_status = PlaybackStatus::Stopped;
        st.native_bonded = false;
        st.follower_volume.clear();
        Ok(())
    }

    /// Stop playback and release every member back to standalone control (unbonding native
    /// ecosystem followers such as Sonos via `BecomeCoordinatorOfStandaloneGroup`).
    pub async fn disband(&self) {
        let _ = self.stop().await;
        let (domain, members) = {
            let mut st = self.inner.state.write().await;
            st.native_bonded = false;
            (st.domain.clone(), st.members.clone())
        };
        match domain {
            SyncGroupDomain::Rasp => {
                self.inner.rasp.release_unused_targets(&[]).await;
            }
            SyncGroupDomain::NativeEcosystem { .. } => {
                let unbond_futs = members.iter().skip(1).map(|f| {
                    let r = Arc::clone(&f.renderer);
                    let name = f.name.clone();
                    async move {
                        if let Err(e) = r.leave_native_group().await {
                            debug!(member = %name, error = %e, "native group unbond during disband failed");
                        }
                    }
                });
                join_all(unbond_futs).await;
            }
        }
    }

    /// Re-verify clock/hardware lock while preserving playback state:
    /// - RASP groups: refresh UDP clock discipline and broadcast a fresh Master clock anchor.
    /// - Native ecosystem groups: re-bond all followers to the coordinator in hardware and return
    ///   the coordinator's current transport status and position without disturbing playback.
    pub async fn resync_with_status(
        &self,
        expected_status: PlaybackStatus,
    ) -> Result<(PlaybackStatus, u64)> {
        let (domain, members) = {
            let st = self.inner.state.read().await;
            (st.domain.clone(), st.members.clone())
        };

        match domain {
            SyncGroupDomain::Rasp => {
                if self.inner.rasp.is_active() {
                    self.inner.rasp.resync_with_status(expected_status).await
                } else {
                    Ok((PlaybackStatus::Stopped, 0))
                }
            }
            SyncGroupDomain::NativeEcosystem { .. } => {
                if members.len() < 2 {
                    return Ok((PlaybackStatus::Stopped, 0));
                }
                self.bond_native_followers(&members, false).await?;
                let snap = members[0].renderer.poll_state().await?;
                let final_status = if expected_status == PlaybackStatus::Stopped {
                    PlaybackStatus::Stopped
                } else {
                    snap.status
                };
                {
                    let mut st = self.inner.state.write().await;
                    st.native_bonded = true;
                    st.group_status = final_status;
                    st.max_drift_ms = 0;
                    st.in_sync = true;
                    st.last_sync_epoch_ms = Some(Utc::now().timestamp_millis());
                    for m in &mut st.members {
                        m.status = final_status;
                        m.measured_drift_ms = 0;
                    }
                }
                Ok((final_status, snap.position_ms))
            }
        }
    }

    pub async fn resync_active_playback(&self) -> Result<()> {
        let status = self.inner.state.read().await.group_status;
        self.resync_with_status(status).await.map(|_| ())
    }

    /// Bond followers in hardware to `members[0]`. When `promote_coordinator` is true (initial
    /// bond), ensures `members[0]` owns its standalone coordinator transport first.
    async fn bond_native_followers(
        &self,
        members: &[GroupMemberEntry],
        promote_coordinator: bool,
    ) -> Result<()> {
        let coord = members.first().ok_or_else(|| {
            ResonanceError::InvalidArgument("group has no coordinator member".into())
        })?;
        let coord_member_id = coord.renderer.native_group_member_id().ok_or_else(|| {
            ResonanceError::InvalidArgument(format!(
                "coordinator '{}' does not expose a native hardware group ID",
                coord.name
            ))
        })?;

        if promote_coordinator {
            coord.renderer.leave_native_group().await?;
        }

        let bond_futs = members.iter().skip(1).map(|f| {
            let r = Arc::clone(&f.renderer);
            let name = f.name.clone();
            let cid = coord_member_id.clone();
            async move {
                let t0 = Instant::now();
                let res = r.join_native_group(&cid).await;
                let rtt_ms = t0.elapsed().as_millis().min(5_000) as u32;
                (f.zone_id.clone(), name, r, res, rtt_ms)
            }
        });
        let results = join_all(bond_futs).await;

        let mut first_err: Option<ResonanceError> = None;
        let mut rtts: HashMap<String, u32> = HashMap::new();
        for (zid, name, _r, res, rtt) in &results {
            rtts.insert(zid.clone(), *rtt);
            if let Err(e) = res
                && first_err.is_none()
            {
                first_err = Some(ResonanceError::AudioHardware(format!(
                    "failed to bond '{}' into native hardware group: {e}",
                    name
                )));
            }
        }

        if let Some(err) = first_err {
            // Roll back any followers that succeeded so speakers aren't left partially bonded.
            let rollback = results.into_iter().filter_map(|(_, _, r, res, _)| {
                if res.is_ok() {
                    Some(async move {
                        let _ = r.leave_native_group().await;
                    })
                } else {
                    None
                }
            });
            join_all(rollback).await;
            return Err(err);
        }

        let mut st = self.inner.state.write().await;
        for m in &mut st.members {
            if let Some(&rtt) = rtts.get(&m.zone_id) {
                m.measured_rtt_ms = rtt;
            }
        }
        st.native_bonded = true;
        Ok(())
    }

    /// Validate that every member's individual capabilities accept `stream` before touching any
    /// hardware, returning a specific per-member `BitPerfectBlocked` error on mismatch.
    fn validate_native_member_capabilities(
        group_name: &str,
        display_name: &str,
        members: &[GroupMemberEntry],
        group_caps: &DeviceCapabilities,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<()> {
        for member in members {
            let mcaps = member.renderer.capabilities();
            if let Err(err) = decide_bit_perfect_stream(
                stream,
                &mcaps,
                policy,
                &member.name,
                display_name,
            ) {
                return Err(match err {
                    ResonanceError::BitPerfectBlocked(reason) => {
                        ResonanceError::BitPerfectBlocked(format!(
                            "Zone '{}' in group '{group_name}' blocked playback: {reason}",
                            member.name
                        ))
                    }
                    other => other,
                });
            }
        }
        decide_bit_perfect_stream(
            stream,
            group_caps,
            policy,
            group_name,
            &format!("{display_name} Native Group"),
        )?;
        Ok(())
    }

    fn build_native_group_signal_path(
        display_name: &str,
        members: &[GroupMemberEntry],
        coord_path: &SignalPath,
        track_title: &str,
        forbid_software_volume: bool,
        follower_volume: &HashMap<String, FollowerVolumeState>,
    ) -> SignalPath {
        let coord_name = members
            .first()
            .map(|m| m.name.as_str())
            .unwrap_or("Coordinator");

        let mut stages = vec![SignalPathStage {
            name: "Source File".into(),
            detail: format!(
                "{} ({})",
                coord_path.source_format.display_badge(),
                track_title
            ),
            status: if coord_path.source_format.is_lossless() {
                SignalStageStatus::BitPerfect
            } else {
                SignalStageStatus::NonBitPerfect
            },
        }];

        // Preserve any DSP / Software Volume / format conversion stages from coordinator path.
        for st in &coord_path.stages {
            if st.status == SignalStageStatus::Enhanced
                || st.name.contains("Volume")
                || st.name.starts_with("Plugin DSP:")
                || st.name.contains("Processed PCM")
            {
                stages.push(st.clone());
            }
        }

        stages.push(SignalPathStage {
            name: format!("{display_name} Native Hardware Group"),
            detail: format!(
                "Hardware-bonded clock-locked sync across {} zones (coordinator: {coord_name})",
                members.len()
            ),
            status: SignalStageStatus::BitPerfect,
        });

        let mut any_non_exclusive = !coord_path.exclusive_mode;
        let mut any_volume_attenuated = !coord_path.software_volume_bypassed;
        let mut follower_non_bp_reason: Option<String> = None;

        for (idx, m) in members.iter().enumerate() {
            let mcaps = m.renderer.capabilities();
            if !mcaps.exclusive_hardware_path {
                any_non_exclusive = true;
            }
            if idx == 0 {
                let status = match &coord_path.verdict {
                    BitPerfectVerdict::BlockedIncompatible { .. } => SignalStageStatus::Blocked,
                    BitPerfectVerdict::EnhancedByPlugins { .. } => SignalStageStatus::Enhanced,
                    BitPerfectVerdict::NonBitPerfect { .. } => SignalStageStatus::NonBitPerfect,
                    BitPerfectVerdict::VerifiedBitPerfect
                    | BitPerfectVerdict::VerifiedBitPerfectUnpacked => {
                        if coord_path.exclusive_mode {
                            SignalStageStatus::HardwareExclusive
                        } else {
                            SignalStageStatus::NonBitPerfect
                        }
                    }
                };
                stages.push(SignalPathStage {
                    name: format!("Coordinator: {}", m.name),
                    detail: format!(
                        "{} @ {} Hz (hardware group coordinator)",
                        coord_path.output_format.display_badge(),
                        coord_path.hardware_clock_rate_hz
                    ),
                    status,
                });
            } else {
                let fvol = follower_volume.get(&m.zone_id);
                let fattenuated = fvol.is_some_and(|v| v.attenuated);
                if fattenuated {
                    any_volume_attenuated = true;
                    if follower_non_bp_reason.is_none() {
                        let desc = if fvol.is_some_and(|v| v.muted) {
                            format!("{}: output muted", m.name)
                        } else if let Some(v) = fvol.and_then(|v| v.volume) {
                            format!("{}: hardware volume attenuated ({v}%)", m.name)
                        } else {
                            format!("{}: hardware volume attenuated", m.name)
                        };
                        follower_non_bp_reason = Some(desc);
                    }
                }
                let fstatus = if fattenuated || !mcaps.exclusive_hardware_path {
                    SignalStageStatus::NonBitPerfect
                } else if matches!(coord_path.verdict, BitPerfectVerdict::EnhancedByPlugins { .. })
                {
                    SignalStageStatus::Enhanced
                } else {
                    SignalStageStatus::HardwareExclusive
                };
                let fdetail = if fattenuated {
                    let vlabel = if fvol.is_some_and(|v| v.muted) {
                        "muted".to_string()
                    } else if let Some(v) = fvol.and_then(|v| v.volume) {
                        format!("volume {v}%")
                    } else {
                        "attenuated".to_string()
                    };
                    format!("Hardware-bonded follower ({vlabel})")
                } else {
                    format!(
                        "{} @ {} Hz (hardware-bonded follower)",
                        coord_path.output_format.display_badge(),
                        coord_path.hardware_clock_rate_hz
                    )
                };
                stages.push(SignalPathStage {
                    name: format!("Follower: {}", m.name),
                    detail: fdetail,
                    status: fstatus,
                });
            }
        }

        let verdict = match &coord_path.verdict {
            BitPerfectVerdict::BlockedIncompatible { reason } => {
                BitPerfectVerdict::BlockedIncompatible {
                    reason: reason.clone(),
                }
            }
            BitPerfectVerdict::EnhancedByPlugins { plugin_names } => {
                BitPerfectVerdict::EnhancedByPlugins {
                    plugin_names: plugin_names.clone(),
                }
            }
            BitPerfectVerdict::NonBitPerfect { reason } => BitPerfectVerdict::NonBitPerfect {
                reason: reason.clone(),
            },
            BitPerfectVerdict::VerifiedBitPerfect
            | BitPerfectVerdict::VerifiedBitPerfectUnpacked => {
                if let Some(reason) = follower_non_bp_reason {
                    BitPerfectVerdict::NonBitPerfect { reason }
                } else {
                    coord_path.verdict.clone()
                }
            }
        };

        let mut path = SignalPath {
            verdict,
            source_format: coord_path.source_format.clone(),
            output_format: AudioFormatSpec {
                codec: coord_path.output_format.codec,
                sample_rate: coord_path.output_format.sample_rate,
                bit_depth: coord_path.output_format.bit_depth,
                channels: coord_path.output_format.channels,
            },
            exclusive_mode: !any_non_exclusive,
            software_volume_bypassed: !any_volume_attenuated && forbid_software_volume,
            hardware_clock_rate_hz: coord_path.hardware_clock_rate_hz,
            stages,
            dsp_telemetry: coord_path.dsp_telemetry.clone(),
        };
        path.enforce_bit_perfect_invariants();
        path
    }
}

#[async_trait]
impl Renderer for ZoneGroupRenderer {
    fn id(&self) -> &str {
        &self.inner.id
    }

    fn name(&self) -> &str {
        "Synchronized Zone Group"
    }

    fn kind(&self) -> RendererKind {
        self.inner
            .state
            .try_read()
            .ok()
            .and_then(|st| st.members.first().map(|m| m.renderer.kind()))
            .unwrap_or(RendererKind::LocalAlsa)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.inner
            .state
            .try_read()
            .map(|st| {
                let mut caps = st.capabilities.clone();
                match st.domain {
                    SyncGroupDomain::Rasp => {
                        caps.supports_gapless = true;
                        caps.supports_seek = true;
                        caps.supports_hardware_volume = self.inner.rasp.supports_software_volume();
                    }
                    SyncGroupDomain::NativeEcosystem { .. } => {
                        caps.supports_hardware_volume = !st.members.is_empty()
                            && st
                                .members
                                .iter()
                                .all(|m| m.renderer.capabilities().supports_hardware_volume);
                    }
                }
                caps
            })
            .unwrap_or_default()
    }

    fn supports_sub_ms_scheduled_start(&self) -> bool {
        self.is_rasp_enabled()
    }

    fn position_resolution_ms(&self) -> u32 {
        self.inner
            .state
            .try_read()
            .map(|st| match st.domain {
                SyncGroupDomain::Rasp => 1,
                SyncGroupDomain::NativeEcosystem { .. } => st
                    .members
                    .first()
                    .map(|m| m.renderer.position_resolution_ms())
                    .unwrap_or(1_000),
            })
            .unwrap_or(1)
    }

    fn seek_resolution_ms(&self) -> u32 {
        self.inner
            .state
            .try_read()
            .map(|st| match st.domain {
                SyncGroupDomain::Rasp => 1,
                SyncGroupDomain::NativeEcosystem { .. } => st
                    .members
                    .first()
                    .map(|m| m.renderer.seek_resolution_ms())
                    .unwrap_or(1_000),
            })
            .unwrap_or(1)
    }

    fn position_reporting_lead_ms(&self) -> u32 {
        self.inner
            .state
            .try_read()
            .map(|st| match st.domain {
                SyncGroupDomain::Rasp => 0,
                SyncGroupDomain::NativeEcosystem { .. } => st
                    .members
                    .first()
                    .map(|m| m.renderer.position_reporting_lead_ms())
                    .unwrap_or(0),
            })
            .unwrap_or(0)
    }

    async fn load_and_play(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let (group_name, members_snapshot, group_caps, already_bonded) = {
            let st = self.inner.state.read().await;
            (
                st.name.clone(),
                st.members.clone(),
                st.capabilities.clone(),
                st.native_bonded,
            )
        };
        let domain = validate_group_sync_domain(&members_snapshot)?;

        match domain {
            SyncGroupDomain::Rasp => {
                let group_path = self
                    .inner
                    .rasp
                    .load_and_play(&group_name, &members_snapshot, stream, policy)
                    .await?;
                {
                    let mut st = self.inner.state.write().await;
                    st.group_status = PlaybackStatus::Playing;
                    st.max_drift_ms = 0;
                    st.in_sync = true;
                    st.last_sync_epoch_ms = Some(Utc::now().timestamp_millis());
                }
                *self
                    .inner
                    .last_signal_path
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = Some(group_path.clone());
                Ok(group_path)
            }
            SyncGroupDomain::NativeEcosystem { display_name, .. } => {
                if self.inner.rasp.is_active() {
                    self.inner.rasp.stop().await;
                }

                // Atomic bit-perfect check across every member before touching hardware.
                Self::validate_native_member_capabilities(
                    &group_name,
                    &display_name,
                    &members_snapshot,
                    &group_caps,
                    stream,
                    policy,
                )?;

                // Bond followers to coordinator in hardware (re-verifying standalone ownership on first bond).
                self.bond_native_followers(&members_snapshot, !already_bonded)
                    .await?;

                // Stream once to the hardware coordinator; hardware locks all bonded followers.
                let coord = &members_snapshot[0];
                let coord_path = coord.renderer.load_and_play(stream, policy).await?;

                // Check bonded followers' hardware volume/mute state so SignalPath is honest
                // even when a secondary room is attenuated below 100% or muted.
                let vol_checks = members_snapshot.iter().skip(1).map(|f| {
                    let zid = f.zone_id.clone();
                    let supports_vol = f.renderer.capabilities().supports_hardware_volume;
                    let r = Arc::clone(&f.renderer);
                    async move {
                        if !supports_vol {
                            return (zid, FollowerVolumeState::default());
                        }
                        match r.poll_state().await {
                            Ok(snap) => {
                                let attenuated =
                                    snap.muted || snap.hardware_volume.is_some_and(|v| v < 100);
                                (
                                    zid,
                                    FollowerVolumeState {
                                        attenuated,
                                        volume: snap.hardware_volume,
                                        muted: snap.muted,
                                    },
                                )
                            }
                            Err(_) => (zid, FollowerVolumeState::default()),
                        }
                    }
                });
                let follower_vol_map: HashMap<String, FollowerVolumeState> =
                    join_all(vol_checks).await.into_iter().collect();

                let group_path = Self::build_native_group_signal_path(
                    &display_name,
                    &members_snapshot,
                    &coord_path,
                    &stream.track.title,
                    policy.forbid_software_volume,
                    &follower_vol_map,
                );

                {
                    let mut st = self.inner.state.write().await;
                    st.group_status = PlaybackStatus::Playing;
                    st.max_drift_ms = 0;
                    st.in_sync = true;
                    st.last_sync_epoch_ms = Some(Utc::now().timestamp_millis());
                    st.native_track_title = Some(stream.track.title.clone());
                    st.native_forbid_sw_vol = policy.forbid_software_volume;
                    st.follower_volume = follower_vol_map;
                    for m in &mut st.members {
                        m.status = PlaybackStatus::Playing;
                        m.measured_drift_ms = 0;
                    }
                }

                *self
                    .inner
                    .last_signal_path
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = Some(group_path.clone());

                info!(
                    group = %group_name,
                    protocol = %display_name,
                    coordinator = %coord.name,
                    members = members_snapshot.len(),
                    track = %stream.track.title,
                    "started native hardware-bonded group playback"
                );
                Ok(group_path)
            }
        }
    }

    async fn preload_next(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<()> {
        if self.inner.rasp.is_active() {
            return self.inner.rasp.preload_next(stream, policy).await;
        }
        Ok(())
    }

    async fn pause(&self) -> Result<()> {
        if self.inner.rasp.is_active() {
            self.inner.rasp.pause().await?;
            let mut st = self.inner.state.write().await;
            st.group_status = PlaybackStatus::Paused;
            for m in &mut st.members {
                m.status = PlaybackStatus::Paused;
            }
            return Ok(());
        }
        let coord = self
            .inner
            .state
            .read()
            .await
            .members
            .first()
            .map(|m| Arc::clone(&m.renderer));
        if let Some(coord) = coord {
            coord.pause().await?;
            let mut st = self.inner.state.write().await;
            st.group_status = PlaybackStatus::Paused;
            for m in &mut st.members {
                m.status = PlaybackStatus::Paused;
            }
        }
        Ok(())
    }

    async fn resume(&self) -> Result<()> {
        if self.inner.rasp.is_active() {
            self.inner.rasp.resume().await?;
            let mut st = self.inner.state.write().await;
            st.group_status = PlaybackStatus::Playing;
            return Ok(());
        }
        let coord = self
            .inner
            .state
            .read()
            .await
            .members
            .first()
            .map(|m| Arc::clone(&m.renderer));
        if let Some(coord) = coord {
            coord.resume().await?;
            let mut st = self.inner.state.write().await;
            st.group_status = PlaybackStatus::Playing;
            for m in &mut st.members {
                m.status = PlaybackStatus::Playing;
            }
        }
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        if self.inner.rasp.is_active() {
            self.inner.rasp.stop().await;
            let mut st = self.inner.state.write().await;
            st.group_status = PlaybackStatus::Stopped;
            st.max_drift_ms = 0;
            for m in &mut st.members {
                m.status = PlaybackStatus::Stopped;
                m.measured_drift_ms = 0;
            }
            return Ok(());
        }
        let coord = self
            .inner
            .state
            .read()
            .await
            .members
            .first()
            .map(|m| Arc::clone(&m.renderer));
        if let Some(coord) = coord {
            let _ = coord.stop().await;
        }
        let mut st = self.inner.state.write().await;
        st.group_status = PlaybackStatus::Stopped;
        st.max_drift_ms = 0;
        for m in &mut st.members {
            m.status = PlaybackStatus::Stopped;
            m.measured_drift_ms = 0;
        }
        Ok(())
    }

    async fn seek(&self, position_ms: u64) -> Result<()> {
        if self.inner.rasp.is_active() {
            return self.inner.rasp.seek(position_ms).await;
        }
        let coord = self
            .inner
            .state
            .read()
            .await
            .members
            .first()
            .map(|m| Arc::clone(&m.renderer));
        if let Some(coord) = coord {
            coord.seek(position_ms).await?;
        }
        Ok(())
    }

    async fn set_volume(&self, volume: u8) -> Result<()> {
        if self.is_rasp_enabled() {
            if self.inner.rasp.set_software_volume(volume)? {
                return Ok(());
            }
            return Err(ResonanceError::BitPerfectBlocked(
                "RASP group outputs run at fixed hardware gain; adjust volume on your DACs/amplifiers or enable a Software Volume DSP plugin on the group".into(),
            ));
        }

        let members = self.inner.state.read().await.members.clone();
        if !members
            .iter()
            .all(|m| m.renderer.capabilities().supports_hardware_volume)
        {
            return Err(ResonanceError::BitPerfectBlocked(
                "one or more grouped zones use fixed hardware output; adjust volume on individual DACs or amplifiers".into(),
            ));
        }
        let futs = members.iter().map(|m| m.renderer.set_volume(volume));
        for r in join_all(futs).await {
            r?;
        }

        // Refresh follower volume tracking and SignalPath honestly.
        let mut st = self.inner.state.write().await;
        let state = &mut *st;
        for m in state.members.iter().skip(1) {
            let entry = state.follower_volume.entry(m.zone_id.clone()).or_default();
            entry.volume = Some(volume);
            entry.attenuated = entry.muted || volume < 100;
        }
        if let SyncGroupDomain::NativeEcosystem { ref display_name, .. } = state.domain
            && let Some(coord_sp) = state.members.first().and_then(|m| m.renderer.current_signal_path())
        {
            let title = state
                .native_track_title
                .as_deref()
                .unwrap_or(state.name.as_str());
            let sp = Self::build_native_group_signal_path(
                display_name,
                &state.members,
                &coord_sp,
                title,
                state.native_forbid_sw_vol,
                &state.follower_volume,
            );
            *self
                .inner
                .last_signal_path
                .write()
                .unwrap_or_else(|e| e.into_inner()) = Some(sp);
        }
        Ok(())
    }

    async fn set_mute(&self, muted: bool) -> Result<()> {
        if self.is_rasp_enabled() {
            if self.inner.rasp.set_software_mute(muted)? {
                return Ok(());
            }
            return Err(ResonanceError::BitPerfectBlocked(
                "RASP group outputs bypass software mute in bit-perfect mode; use Pause or enable a Software Volume DSP plugin on the group".into(),
            ));
        }

        let members = self.inner.state.read().await.members.clone();
        if !members
            .iter()
            .all(|m| m.renderer.capabilities().supports_hardware_volume)
        {
            return Err(ResonanceError::BitPerfectBlocked(
                "one or more grouped zones use fixed hardware output and cannot be muted in software".into(),
            ));
        }
        let futs = members.iter().map(|m| m.renderer.set_mute(muted));
        for r in join_all(futs).await {
            r?;
        }

        let mut st = self.inner.state.write().await;
        let state = &mut *st;
        for m in state.members.iter().skip(1) {
            let entry = state.follower_volume.entry(m.zone_id.clone()).or_default();
            entry.muted = muted;
            entry.attenuated = muted || entry.volume.is_some_and(|v| v < 100);
        }
        if let SyncGroupDomain::NativeEcosystem { ref display_name, .. } = state.domain
            && let Some(coord_sp) = state.members.first().and_then(|m| m.renderer.current_signal_path())
        {
            let title = state
                .native_track_title
                .as_deref()
                .unwrap_or(state.name.as_str());
            let sp = Self::build_native_group_signal_path(
                display_name,
                &state.members,
                &coord_sp,
                title,
                state.native_forbid_sw_vol,
                &state.follower_volume,
            );
            *self
                .inner
                .last_signal_path
                .write()
                .unwrap_or_else(|e| e.into_inner()) = Some(sp);
        }
        Ok(())
    }

    async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
        if self.inner.rasp.is_active() {
            let snap = self.inner.rasp.poll_state();
            if snap.status == PlaybackStatus::Stopped {
                let mut st = self.inner.state.write().await;
                st.group_status = PlaybackStatus::Stopped;
            }
            return Ok(snap);
        }

        let (domain, coord) = {
            let st = self.inner.state.read().await;
            (
                st.domain.clone(),
                st.members.first().map(|m| Arc::clone(&m.renderer)),
            )
        };
        if matches!(domain, SyncGroupDomain::Rasp) {
            return Ok(RendererTransportSnapshot {
                status: PlaybackStatus::Stopped,
                position_ms: 0,
                duration_ms: 0,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            });
        }
        let Some(coord) = coord else {
            return Ok(RendererTransportSnapshot {
                status: PlaybackStatus::Stopped,
                position_ms: 0,
                duration_ms: 0,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            });
        };

        let t0 = Instant::now();
        let snap = match coord.poll_state().await {
            Ok(s) => s,
            Err(e) => {
                warn!(group_id = %self.inner.id, error = %e, "native group coordinator poll failed");
                return Err(e);
            }
        };
        let rtt_ms = t0.elapsed().as_millis().min(5_000) as u32;

        {
            let mut st = self.inner.state.write().await;
            st.group_status = snap.status;
            st.max_drift_ms = 0;
            st.in_sync = true;
            for (idx, m) in st.members.iter_mut().enumerate() {
                m.status = snap.status;
                m.measured_drift_ms = 0;
                if idx == 0 {
                    m.measured_rtt_ms = rtt_ms;
                }
            }
            if let SyncGroupDomain::NativeEcosystem { ref display_name, .. } = st.domain
                && let Some(coord_sp) = coord.current_signal_path()
            {
                let title = st
                    .native_track_title
                    .as_deref()
                    .unwrap_or(st.name.as_str());
                let sp = Self::build_native_group_signal_path(
                    display_name,
                    &st.members,
                    &coord_sp,
                    title,
                    st.native_forbid_sw_vol,
                    &st.follower_volume,
                );
                *self
                    .inner
                    .last_signal_path
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = Some(sp);
            }
        }

        Ok(snap)
    }

    fn current_signal_path(&self) -> Option<SignalPath> {
        if let Some(sp) = self.inner.rasp.current_signal_path() {
            return Some(sp);
        }
        self.inner
            .last_signal_path
            .read()
            .ok()
            .and_then(|g| g.clone())
    }

    fn meter_snapshot(&self) -> AudioMeterSnapshot {
        if self.inner.rasp.is_active() {
            return self.inner.rasp.meter_snapshot();
        }
        AudioMeterSnapshot::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::{AudioCodec, Track};
    use std::sync::Mutex;

    struct FakeRenderer {
        id: String,
        name: String,
        kind: RendererKind,
        caps: DeviceCapabilities,
        domain: Option<SyncGroupDomain>,
        native_member_id: Option<String>,
        local_hw_path: Option<String>,
        joined_to: Mutex<Vec<String>>,
        left_count: Mutex<usize>,
        played_urls: Mutex<Vec<String>>,
        paused: Mutex<usize>,
        resumed: Mutex<usize>,
        stopped: Mutex<usize>,
        seeks: Mutex<Vec<u64>>,
        volumes: Mutex<Vec<u8>>,
        mutes: Mutex<Vec<bool>>,
        current_vol: Mutex<Option<u8>>,
        current_muted: Mutex<bool>,
        status: Mutex<PlaybackStatus>,
        last_sp: Mutex<Option<SignalPath>>,
    }

    impl FakeRenderer {
        fn new_non_sync(id: &str, name: &str, kind: RendererKind) -> Arc<Self> {
            Arc::new(Self {
                id: id.into(),
                name: name.into(),
                kind,
                caps: DeviceCapabilities::default(),
                domain: None,
                native_member_id: None,
                local_hw_path: None,
                joined_to: Mutex::new(Vec::new()),
                left_count: Mutex::new(0),
                played_urls: Mutex::new(Vec::new()),
                paused: Mutex::new(0),
                resumed: Mutex::new(0),
                stopped: Mutex::new(0),
                seeks: Mutex::new(Vec::new()),
                volumes: Mutex::new(Vec::new()),
                mutes: Mutex::new(Vec::new()),
                current_vol: Mutex::new(Some(100)),
                current_muted: Mutex::new(false),
                status: Mutex::new(PlaybackStatus::Stopped),
                last_sp: Mutex::new(None),
            })
        }

        fn new_rasp(id: &str, name: &str, hw_path: &str) -> Arc<Self> {
            Arc::new(Self {
                id: id.into(),
                name: name.into(),
                kind: RendererKind::LocalAlsa,
                caps: DeviceCapabilities::default(),
                domain: Some(SyncGroupDomain::Rasp),
                native_member_id: None,
                local_hw_path: Some(hw_path.into()),
                joined_to: Mutex::new(Vec::new()),
                left_count: Mutex::new(0),
                played_urls: Mutex::new(Vec::new()),
                paused: Mutex::new(0),
                resumed: Mutex::new(0),
                stopped: Mutex::new(0),
                seeks: Mutex::new(Vec::new()),
                volumes: Mutex::new(Vec::new()),
                mutes: Mutex::new(Vec::new()),
                current_vol: Mutex::new(None),
                current_muted: Mutex::new(false),
                status: Mutex::new(PlaybackStatus::Stopped),
                last_sp: Mutex::new(None),
            })
        }

        fn new_sonos(id: &str, name: &str, rincon: &str, is_s2: bool) -> Arc<Self> {
            let max_bits = if is_s2 { 24 } else { 16 };
            let caps = DeviceCapabilities {
                supported_codecs: vec![
                    AudioCodec::Flac,
                    AudioCodec::Alac,
                    AudioCodec::Wav,
                    AudioCodec::Aiff,
                ],
                native_sample_rates: vec![44_100, 48_000],
                native_bit_depths: if is_s2 { vec![16, 24] } else { vec![16] },
                max_sample_rate: Some(48_000),
                max_bit_depth: Some(max_bits),
                supports_gapless: false,
                supports_seek: true,
                supports_hardware_volume: true,
                exclusive_hardware_path: true,
                protocol_info: vec!["sonos-native-group".into(), "native-group-sync".into()],
            };
            Arc::new(Self {
                id: id.into(),
                name: name.into(),
                kind: RendererKind::Plugin,
                caps,
                domain: Some(SyncGroupDomain::NativeEcosystem {
                    domain_id: "org.resonance.renderer.sonos".into(),
                    display_name: "Sonos".into(),
                }),
                native_member_id: Some(format!("uuid:{rincon}")),
                local_hw_path: None,
                joined_to: Mutex::new(Vec::new()),
                left_count: Mutex::new(0),
                played_urls: Mutex::new(Vec::new()),
                paused: Mutex::new(0),
                resumed: Mutex::new(0),
                stopped: Mutex::new(0),
                seeks: Mutex::new(Vec::new()),
                volumes: Mutex::new(Vec::new()),
                mutes: Mutex::new(Vec::new()),
                current_vol: Mutex::new(Some(100)),
                current_muted: Mutex::new(false),
                status: Mutex::new(PlaybackStatus::Stopped),
                last_sp: Mutex::new(None),
            })
        }
    }

    #[async_trait]
    impl Renderer for FakeRenderer {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            &self.name
        }
        fn kind(&self) -> RendererKind {
            self.kind
        }
        fn capabilities(&self) -> DeviceCapabilities {
            self.caps.clone()
        }
        fn rasp_local_hardware_path(&self) -> Option<String> {
            self.local_hw_path.clone()
        }
        fn sync_group_domain(&self) -> Option<SyncGroupDomain> {
            self.domain.clone()
        }
        fn native_group_member_id(&self) -> Option<String> {
            self.native_member_id.clone()
        }
        async fn join_native_group(&self, coordinator_member_id: &str) -> Result<()> {
            self.joined_to
                .lock()
                .unwrap()
                .push(coordinator_member_id.to_string());
            Ok(())
        }
        async fn leave_native_group(&self) -> Result<()> {
            *self.left_count.lock().unwrap() += 1;
            Ok(())
        }
        async fn load_and_play(
            &self,
            stream: &PlayableStream,
            policy: &BitPerfectPolicy,
        ) -> Result<SignalPath> {
            let (_plan, mut sp) =
                decide_bit_perfect_stream(stream, &self.caps, policy, &self.name, "Sonos")?;
            let vol = *self.current_vol.lock().unwrap();
            let muted = *self.current_muted.lock().unwrap();
            if muted || vol.is_some_and(|v| v < 100) {
                sp.software_volume_bypassed = false;
                sp.verdict = BitPerfectVerdict::NonBitPerfect {
                    reason: "Digital volume attenuation active".into(),
                };
            }
            sp.enforce_bit_perfect_invariants();
            self.played_urls
                .lock()
                .unwrap()
                .push(stream.raw_stream_url.clone());
            *self.status.lock().unwrap() = PlaybackStatus::Playing;
            *self.last_sp.lock().unwrap() = Some(sp.clone());
            Ok(sp)
        }
        async fn pause(&self) -> Result<()> {
            *self.paused.lock().unwrap() += 1;
            *self.status.lock().unwrap() = PlaybackStatus::Paused;
            Ok(())
        }
        async fn resume(&self) -> Result<()> {
            *self.resumed.lock().unwrap() += 1;
            *self.status.lock().unwrap() = PlaybackStatus::Playing;
            Ok(())
        }
        async fn stop(&self) -> Result<()> {
            *self.stopped.lock().unwrap() += 1;
            *self.status.lock().unwrap() = PlaybackStatus::Stopped;
            Ok(())
        }
        async fn seek(&self, position_ms: u64) -> Result<()> {
            self.seeks.lock().unwrap().push(position_ms);
            Ok(())
        }
        async fn set_volume(&self, volume: u8) -> Result<()> {
            self.volumes.lock().unwrap().push(volume);
            *self.current_vol.lock().unwrap() = Some(volume);
            if let Some(sp) = self.last_sp.lock().unwrap().as_mut() {
                if volume < 100 {
                    sp.software_volume_bypassed = false;
                    sp.verdict = BitPerfectVerdict::NonBitPerfect {
                        reason: format!("Volume {volume}%"),
                    };
                } else {
                    sp.software_volume_bypassed = true;
                    sp.verdict = BitPerfectVerdict::VerifiedBitPerfect;
                }
                sp.enforce_bit_perfect_invariants();
            }
            Ok(())
        }
        async fn set_mute(&self, muted: bool) -> Result<()> {
            self.mutes.lock().unwrap().push(muted);
            *self.current_muted.lock().unwrap() = muted;
            Ok(())
        }
        async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
            Ok(RendererTransportSnapshot {
                status: *self.status.lock().unwrap(),
                position_ms: 12_000,
                duration_ms: 240_000,
                hardware_volume: *self.current_vol.lock().unwrap(),
                muted: *self.current_muted.lock().unwrap(),
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            })
        }
        fn current_signal_path(&self) -> Option<SignalPath> {
            self.last_sp.lock().unwrap().clone()
        }
    }

    fn member(r: Arc<dyn Renderer>, offset_ms: i32) -> GroupMemberEntry {
        GroupMemberEntry {
            zone_id: r.id().to_string(),
            name: r.name().to_string(),
            renderer: r,
            sync_offset_ms: offset_ms,
            measured_rtt_ms: 0,
            measured_drift_ms: 0,
            status: PlaybackStatus::Stopped,
        }
    }

    fn sample_stream(sample_rate: u32, bit_depth: u8) -> PlayableStream {
        PlayableStream {
            track: Track {
                id: "t1".into(),
                album_id: Some("al1".into()),
                album_title: Some("Album".into()),
                artist_id: Some("a1".into()),
                artist_name: Some("Artist".into()),
                title: "Test Song".into(),
                track_number: Some(1),
                disc_number: Some(1),
                duration_ms: 240_000,
                composer: None,
                genre: None,
                year: Some(2026),
                codec: AudioCodec::Flac,
                sample_rate,
                bit_depth,
                channels: 2,
                file_path: "/music/test.flac".into(),
                file_size_bytes: 10_000_000,
                artwork_id: None,
                created_at: 0,
            },
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t1.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t1/lossless.wav".into(),
            artwork_url: None,
        }
    }

    #[test]
    fn test_strict_sync_domain_rejects_best_effort_and_mixed_protocols() {
        let rasp_a = FakeRenderer::new_rasp("dac-a", "USB DAC A", "hw:0,0");
        let rasp_b = FakeRenderer::new_rasp("dac-b", "USB DAC B", "hw:1,0");
        let sonos_a = FakeRenderer::new_sonos("sonos-a", "Living Room", "RINCON_AAA", true);
        let sonos_b = FakeRenderer::new_sonos("sonos-b", "Kitchen", "RINCON_BBB", true);

        // Allowed: RASP + RASP and Sonos + Sonos
        assert_eq!(
            validate_group_sync_domain(&[member(rasp_a.clone(), 0), member(rasp_b.clone(), 15)])
                .unwrap(),
            SyncGroupDomain::Rasp
        );
        assert!(matches!(
            validate_group_sync_domain(&[member(sonos_a.clone(), 0), member(sonos_b.clone(), 0)])
                .unwrap(),
            SyncGroupDomain::NativeEcosystem { .. }
        ));

        // Rejected: cross-protocol RASP + Sonos
        let err = validate_group_sync_domain(&[member(rasp_a.clone(), 0), member(sonos_a.clone(), 0)])
            .unwrap_err();
        assert!(
            matches!(err, ResonanceError::InvalidArgument(ref msg) if msg.contains("same hardware sync protocol")),
            "expected cross-protocol rejection, got {err:?}"
        );

        // Rejected: every non-hardware-synced protocol even with 2 identical devices
        for kind in [
            RendererKind::OpenHome,
            RendererKind::UpnpAv,
            RendererKind::Mpd,
            RendererKind::SlimProto,
            RendererKind::Plugin, // e.g. AirPlay / Chromecast without native_group_sync
        ] {
            let a = FakeRenderer::new_non_sync("a", "Device A", kind);
            let b = FakeRenderer::new_non_sync("b", "Device B", kind);
            let res = validate_group_sync_domain(&[member(a.clone(), 0), member(b, 0)]);
            assert!(
                matches!(res, Err(ResonanceError::InvalidArgument(_))),
                "protocol {kind:?} must be rejected from multi-room grouping, got {res:?}"
            );
            // Also rejected when paired with RASP or Sonos
            assert!(validate_group_sync_domain(&[member(rasp_a.clone(), 0), member(a.clone(), 0)]).is_err());
            assert!(validate_group_sync_domain(&[member(sonos_a.clone(), 0), member(a, 0)]).is_err());
        }

        // Rejected: manual non-zero offset on Sonos native group
        assert!(
            validate_group_sync_domain(&[member(sonos_a, 0), member(sonos_b, 40)]).is_err(),
            "manual delay offset on Sonos native group must be rejected"
        );
    }

    #[tokio::test]
    async fn test_sonos_native_group_bonding_s1_s2_guard_transport_and_disband() {
        let s2_coord = FakeRenderer::new_sonos("sonos-lr", "Living Room (Era 300)", "RINCON_LR", true);
        let s1_follow = FakeRenderer::new_sonos("sonos-kt", "Kitchen (Play:1)", "RINCON_KT", false);

        let group = ZoneGroupRenderer::new(
            "grp-sonos".into(),
            "Downstairs Sonos".into(),
            vec![member(s2_coord.clone(), 0), member(s1_follow.clone(), 0)],
        )
        .unwrap();

        assert!(!group.is_rasp_enabled());
        let caps = group.current_capabilities().await;
        // S2 (24/48) + S1 (16/48) -> intersection caps at 16-bit / 48 kHz
        assert_eq!(caps.max_sample_rate, Some(48_000));
        assert_eq!(caps.max_bit_depth, Some(16));

        let policy = BitPerfectPolicy::default();

        // 24-bit track must be blocked atomically because Kitchen (Sonos S1) is 16-bit max
        let err_24 = group
            .load_and_play(&sample_stream(48_000, 24), &policy)
            .await
            .unwrap_err();
        assert!(
            matches!(err_24, ResonanceError::BitPerfectBlocked(ref m) if m.contains("Kitchen")),
            "expected S1 16-bit guard mentioning Kitchen, got {err_24:?}"
        );
        assert!(s2_coord.played_urls.lock().unwrap().is_empty());
        assert!(s1_follow.joined_to.lock().unwrap().is_empty());

        // 16-bit / 44.1 kHz plays: coordinator promoted standalone, follower bonded via x-rincon,
        // and stream sent ONLY to coordinator!
        let sp = group
            .load_and_play(&sample_stream(44_100, 16), &policy)
            .await
            .unwrap();
        assert_eq!(sp.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        assert!(sp.stages.iter().any(|s| s.name == "Sonos Native Hardware Group"));
        assert_eq!(*s2_coord.left_count.lock().unwrap(), 1);
        assert_eq!(s1_follow.joined_to.lock().unwrap().as_slice(), &["uuid:RINCON_LR"]);
        assert_eq!(s2_coord.played_urls.lock().unwrap().len(), 1);
        assert!(
            s1_follow.played_urls.lock().unwrap().is_empty(),
            "follower must never receive a separate HTTP audio stream"
        );

        // Transport (pause / seek / resume) drives coordinator only
        group.pause().await.unwrap();
        assert_eq!(*s2_coord.paused.lock().unwrap(), 1);
        assert_eq!(*s1_follow.paused.lock().unwrap(), 0);

        group.seek(30_000).await.unwrap();
        assert_eq!(s2_coord.seeks.lock().unwrap().as_slice(), &[30_000]);
        assert!(s1_follow.seeks.lock().unwrap().is_empty());

        group.resume().await.unwrap();
        assert_eq!(*s2_coord.resumed.lock().unwrap(), 1);
        assert_eq!(*s1_follow.resumed.lock().unwrap(), 0);

        // Volume fans out to all speakers and honestly updates SignalPath
        group.set_volume(65).await.unwrap();
        assert_eq!(s2_coord.volumes.lock().unwrap().as_slice(), &[65]);
        assert_eq!(s1_follow.volumes.lock().unwrap().as_slice(), &[65]);
        let sp_att = group.current_signal_path().unwrap();
        assert!(matches!(sp_att.verdict, BitPerfectVerdict::NonBitPerfect { .. }));

        // Disband stops coordinator and releases follower back to standalone
        group.disband().await;
        assert_eq!(*s2_coord.stopped.lock().unwrap(), 1);
        assert_eq!(*s1_follow.left_count.lock().unwrap(), 1);
    }
}
