//! `zwlr_output_manager_v1` adapter.

use std::{collections::HashSet, time::Duration};

use indexmap::IndexMap;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    backend::ObjectId,
    protocol::{wl_output, wl_registry},
};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};

use crate::{
    Result,
    compositor::{
        CompositorAdapter, CompositorError, FeatureKind, HeadState, ModeInfo, OutputMode,
        OutputPlan, OutputSnapshot, Transform, wayland::WaylandSession,
    },
};

const APPLY_TIMEOUT: Duration = Duration::from_secs(5);
const MANAGER_VERSION: u32 = 4;

pub(crate) struct WlrCompositor {
    session: WaylandSession<State>,
    manager: ZwlrOutputManagerV1,
}

impl WlrCompositor {
    pub(crate) fn connect() -> Result<Option<Self>> {
        let Some(mut session) = WaylandSession::<State>::connect_to_env()? else {
            return Ok(None);
        };
        let _ = session.registry();
        session.roundtrip("wlr: registry")?;
        let Some(manager) = session.state.manager.take() else {
            return Ok(None);
        };
        let mut compositor = Self { session, manager };
        compositor.refresh()?;
        Ok(Some(compositor))
    }

    fn poll_live<T>(
        &mut self,
        reason: &'static str,
        mut ready: impl FnMut(&mut State) -> Option<T>,
    ) -> Result<T> {
        self.session.poll_until(reason, APPLY_TIMEOUT, |session| {
            if !session.state.manager_alive {
                return Err(CompositorError::CompositorWentAway.into());
            }
            Ok(ready(&mut session.state))
        })
    }

    fn refresh(&mut self) -> Result<u32> {
        self.session.roundtrip("wlr: refresh")?;
        self.poll_live("wlr output state", |state| state.serial)
    }

    fn apply_plan(&mut self, plan: &OutputPlan, strict: bool) -> Result<()> {
        let plan = plan.for_adapter(self);

        // Hotplug can invalidate the serial between refresh and apply.
        for attempt in 0..2 {
            let serial = self.refresh()?;
            if strict && self.session.state.has_enabled_without_mode() {
                // TODO: support COSMIC mirroring through its output-management extension:
                // https://github.com/pop-os/cosmic-protocols/blob/main/unstable/cosmic-output-management-unstable-v1.xml
                return Err(CompositorError::ApplyRejected {
                    reason: "enabled output has no current mode; cannot preserve its layout",
                }
                .into());
            }
            for enable in &plan.enables {
                if self
                    .session
                    .state
                    .devices
                    .values()
                    .any(|d| d.name == enable.name)
                {
                    continue;
                }
                if strict {
                    return Err(CompositorError::ApplyRejected {
                        reason: "requested output is no longer available",
                    }
                    .into());
                }
                log::warn!(
                    "wlr restore: output `{}` is no longer available; skipping",
                    enable.name
                );
            }
            match self.submit(&plan, serial)? {
                ApplyResult::Applied => return Ok(()),
                ApplyResult::Failed => {
                    return Err(CompositorError::ApplyFailed { reason: None }.into());
                }
                ApplyResult::Cancelled if attempt == 0 => continue,
                ApplyResult::Cancelled => {
                    return Err(CompositorError::ApplyRejected {
                        reason: "output configuration changed during apply",
                    }
                    .into());
                }
            }
        }
        unreachable!()
    }

    fn submit(&mut self, plan: &OutputPlan, serial: u32) -> Result<ApplyResult> {
        let cfg = self
            .manager
            .create_configuration(serial, self.session.qhandle(), ());

        // wlr requires each head exactly once, including untouched outputs.
        for (id, device) in &self.session.state.devices {
            let Some(proxy) = &device.proxy else {
                continue;
            };
            let head = self.session.state.head(device);
            let target = plan.target_for(&head);
            if !target.enabled {
                cfg.disable_head(proxy);
                continue;
            }
            let config = cfg.enable_head(proxy, self.session.qhandle(), ());
            if let Some(mode) = target.mode
                && (!head.enabled || Some(mode) != head.mode)
            {
                if let Some(mode_proxy) = self.session.state.find_mode(*id, mode) {
                    config.set_mode(mode_proxy);
                } else {
                    config.set_custom_mode(mode.width, mode.height, mode.refresh_mhz);
                }
            }
            if let Some((x, y)) = target.position
                && (!head.enabled || Some((x, y)) != head.position)
            {
                config.set_position(x, y);
            }
            if let Some(scale) = target.scale
                && (!head.enabled || Some(scale) != head.scale)
            {
                config.set_scale(scale);
            }
            if let Some(transform) = target.transform
                && (!head.enabled || Some(transform) != head.transform)
            {
                config.set_transform(to_wl_transform(transform));
            }
        }

        self.session.state.pending_configuration = Some(cfg.id());
        self.session.state.apply_result = None;
        cfg.apply();
        let result = self.poll_live("wlr apply", |state| state.apply_result.take());
        cfg.destroy();
        self.session.state.pending_configuration = None;
        result
    }
}

impl CompositorAdapter for WlrCompositor {
    fn name(&self) -> &'static str {
        "wlr"
    }

    fn supported_features(&self) -> HashSet<FeatureKind> {
        HashSet::new()
    }

    fn snapshot(&mut self) -> Result<OutputSnapshot> {
        self.refresh()?;
        Ok(OutputSnapshot {
            heads: self
                .session
                .state
                .devices
                .values()
                .map(|device| self.session.state.head(device))
                .collect(),
            physical_layout: false,
        })
    }

    fn apply(&mut self, plan: &OutputPlan) -> Result<()> {
        self.apply_plan(plan, true)
    }

    fn restore(&mut self, plan: &OutputPlan) -> Result<()> {
        self.apply_plan(plan, false)
    }
}

fn to_wl_transform(transform: Transform) -> wl_output::Transform {
    match transform {
        Transform::Normal => wl_output::Transform::Normal,
        Transform::Rot90 => wl_output::Transform::_90,
        Transform::Rot180 => wl_output::Transform::_180,
        Transform::Rot270 => wl_output::Transform::_270,
        Transform::Flipped => wl_output::Transform::Flipped,
        Transform::FlippedRot90 => wl_output::Transform::Flipped90,
        Transform::FlippedRot180 => wl_output::Transform::Flipped180,
        Transform::FlippedRot270 => wl_output::Transform::Flipped270,
    }
}

#[derive(Default)]
struct State {
    manager: Option<ZwlrOutputManagerV1>,
    manager_name: Option<u32>,
    manager_alive: bool,
    // Invalidated by updates until the manager sends done.
    serial: Option<u32>,
    devices: IndexMap<u32, Device>,
    modes: IndexMap<u32, (u32, OutputMode<ZwlrOutputModeV1>)>,
    pending_configuration: Option<ObjectId>,
    apply_result: Option<ApplyResult>,
}

#[derive(Default)]
struct Device {
    proxy: Option<ZwlrOutputHeadV1>,
    name: String,
    enabled: bool,
    current_mode: Option<u32>,
    position: Option<(i32, i32)>,
    scale: Option<f64>,
    transform: Option<Transform>,
}

enum ApplyResult {
    Applied,
    Failed,
    Cancelled,
}

impl State {
    fn head(&self, device: &Device) -> HeadState {
        HeadState {
            name: device.name.clone(),
            enabled: device.enabled,
            mode: device
                .current_mode
                .and_then(|id| self.modes.get(&id))
                .map(|(_, mode)| mode.info),
            position: device.position,
            scale: device.scale,
            transform: device.transform,
            color_mode: None,
        }
    }

    fn has_enabled_without_mode(&self) -> bool {
        self.devices.values().any(|d| {
            d.enabled
                && d.current_mode
                    .is_none_or(|id| !self.modes.contains_key(&id))
        })
    }

    fn find_mode_id(&self, device_id: u32, want: ModeInfo) -> Option<u32> {
        self.modes
            .iter()
            .filter(|(_, (parent, data))| {
                *parent == device_id
                    && data.info.width == want.width
                    && data.info.height == want.height
            })
            .min_by_key(|(_, (_, data))| data.info.refresh_mhz.abs_diff(want.refresh_mhz))
            .map(|(id, _)| *id)
    }

    fn find_mode(&self, device_id: u32, want: ModeInfo) -> Option<&ZwlrOutputModeV1> {
        let mode_id = self.find_mode_id(device_id, want)?;
        self.modes.get(&mode_id)?.1.proxy.as_ref()
    }

    fn remove_device(&mut self, id: u32) {
        self.devices.shift_remove(&id);
        self.modes.retain(|_, (parent, _)| *parent != id);
    }

    fn remove_mode(&mut self, id: u32) {
        self.modes.shift_remove(&id);
        for device in self.devices.values_mut() {
            if device.current_mode == Some(id) {
                device.current_mode = None;
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qhandle: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "zwlr_output_manager_v1" && state.manager_name.is_none() => {
                state.manager =
                    Some(registry.bind(name, version.min(MANAGER_VERSION), qhandle, ()));
                state.manager_name = Some(name);
                state.manager_alive = true;
            }
            wl_registry::Event::GlobalRemove { name } if state.manager_name == Some(name) => {
                state.manager_alive = false;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for State {
    wayland_client::event_created_child!(State, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);

    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head } => {
                state.serial = None;
                state.devices.insert(
                    head.id().protocol_id(),
                    Device {
                        proxy: Some(head),
                        ..Default::default()
                    },
                );
            }
            zwlr_output_manager_v1::Event::Done { serial } => state.serial = Some(serial),
            zwlr_output_manager_v1::Event::Finished => state.manager_alive = false,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputHeadV1, ()> for State {
    wayland_client::event_created_child!(State, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);

    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_head_v1::Event::*;
        let id = proxy.id().protocol_id();
        state.serial = None;
        if matches!(event, Finished) {
            state.remove_device(id);
            if proxy.version() >= 3 {
                proxy.release();
            }
            return;
        }
        let Some(device) = state.devices.get_mut(&id) else {
            return;
        };
        match event {
            Name { name } => device.name = name,
            Enabled { enabled } => device.enabled = enabled != 0,
            Mode { mode } => {
                state.modes.insert(
                    mode.id().protocol_id(),
                    (
                        id,
                        OutputMode {
                            proxy: Some(mode),
                            ..Default::default()
                        },
                    ),
                );
            }
            CurrentMode { mode } => device.current_mode = Some(mode.id().protocol_id()),
            Position { x, y } => device.position = Some((x, y)),
            Scale { scale } => device.scale = Some(scale),
            Transform {
                transform: WEnum::Value(t),
            } => device.transform = crate::compositor::Transform::try_from(t as u32).ok(),
            Transform {
                transform: WEnum::Unknown(_),
            } => device.transform = None,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputModeV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_mode_v1::Event::*;
        let id = proxy.id().protocol_id();
        state.serial = None;
        if matches!(event, Finished) {
            state.remove_mode(id);
            if proxy.version() >= 3 {
                proxy.release();
            }
            return;
        }
        let Some((_, mode)) = state.modes.get_mut(&id) else {
            return;
        };
        match event {
            Size { width, height } => {
                mode.info.width = width;
                mode.info.height = height;
            }
            Refresh { refresh } => mode.info.refresh_mhz = refresh,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.pending_configuration.as_ref() != Some(&proxy.id()) {
            return;
        }
        state.apply_result = match event {
            zwlr_output_configuration_v1::Event::Succeeded => Some(ApplyResult::Applied),
            zwlr_output_configuration_v1::Event::Failed => Some(ApplyResult::Failed),
            zwlr_output_configuration_v1::Event::Cancelled => Some(ApplyResult::Cancelled),
            _ => None,
        };
    }
}

wayland_client::delegate_noop!(State: ignore ZwlrOutputConfigurationHeadV1);

#[cfg(test)]
mod tests {
    use super::*;

    fn info(width: i32, height: i32, refresh_mhz: i32) -> ModeInfo {
        ModeInfo {
            width,
            height,
            refresh_mhz,
        }
    }

    fn mode(width: i32, height: i32, refresh_mhz: i32) -> OutputMode<ZwlrOutputModeV1> {
        OutputMode {
            proxy: None,
            info: info(width, height, refresh_mhz),
        }
    }

    #[test]
    fn connect_returns_none_when_no_wayland_display() {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            assert!(WlrCompositor::connect().unwrap().is_none());
        }
    }

    #[test]
    fn find_mode_id_prefers_exact_then_closest_refresh() {
        let mut state = State::default();
        state.modes.insert(10, (1, mode(1920, 1080, 59_934)));
        state.modes.insert(11, (1, mode(1920, 1080, 60_000)));
        state.modes.insert(12, (2, mode(1920, 1080, 59_940)));

        assert_eq!(state.find_mode_id(1, info(1920, 1080, 60_000)), Some(11));
        assert_eq!(state.find_mode_id(1, info(1920, 1080, 59_940)), Some(10));
        assert_eq!(state.find_mode_id(1, info(2560, 1440, 60_000)), None);
    }

    #[test]
    fn remove_device_and_mode_update_state() {
        let mut state = State::default();
        for (id, name, mode_id) in [(1, "DP-1", 10), (2, "HDMI-A-1", 20)] {
            state.devices.insert(
                id,
                Device {
                    name: name.into(),
                    enabled: true,
                    current_mode: Some(mode_id),
                    ..Default::default()
                },
            );
        }
        state.modes.insert(10, (1, mode(1920, 1080, 60_000)));
        state.modes.insert(20, (2, mode(2560, 1440, 60_000)));

        assert!(!state.has_enabled_without_mode());

        state.remove_mode(10);
        assert_eq!(state.devices[&1].current_mode, None);
        assert!(state.has_enabled_without_mode());

        state.remove_device(1);
        assert!(!state.has_enabled_without_mode());
        assert_eq!(state.modes.keys().copied().collect::<Vec<_>>(), [20]);
    }
}
