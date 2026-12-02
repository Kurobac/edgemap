use std::collections::HashSet;
use std::fmt;
use std::io;
use std::os::fd::AsRawFd;
use std::sync::{Arc, RwLock};

use log::{debug, error, info, trace, warn};
use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};
use std::os::fd::AsFd;

use crate::codec::{
    CodecError, CodecPipeline, ControllerFrame, FeatureReportCache, PhysicalOutputState,
    TargetCodec,
};
use crate::config::ActiveConfig;
use crate::control::{ControlRequest, ControlServer, PendingRequest};
use crate::device::{HidrawDevice, SonyDeviceKind};
use crate::mapping::MappingConfig;
use crate::shutdown::ShutdownSignal;
use crate::uhid::UhidDevice;
use std::time::{Duration, Instant};

mod haptics;
mod output;
mod pipeline;
mod repeat;
mod runtime;
mod uhid_events;

pub(crate) use haptics::bt_haptics_buffer_from_env;
use haptics::LiveHaptics;
use pipeline::{transform, transform_timer};
pub(crate) use repeat::validate_repeat_env;
use repeat::RepeatInput;
use runtime::{MappingRuntimes, ALL_BUTTONS};

#[cfg(test)]
use repeat::{advance_repeat_report, parse_repeat_hz, parse_repeat_mode, RepeatMode, RepeatTarget};

#[derive(Debug)]
pub enum ExitReason {
    UserShutdown,
    DeviceGone,
    ConfigChanged(PendingRequest),
    FatalError,
}

struct EscapedLogValue<'a>(&'a str);

impl fmt::Display for EscapedLogValue<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}", self.0)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ConfigApply {
    Applied,
    RebuildTarget,
}

pub(crate) struct ProxyInit {
    pub(crate) uhid: UhidDevice,
    pub(crate) keyboard: crate::keyboard::KeyboardDevice,
    pub(crate) mapping: Arc<RwLock<MappingConfig>>,
    pub(crate) active_config: Option<ActiveConfig>,
    pub(crate) report_cache: FeatureReportCache,
    pub(crate) codec: CodecPipeline,
    pub(crate) source_kind: SonyDeviceKind,
    pub(crate) output_device_config: String,
    pub(crate) force_audio_haptics: bool,
}

static DISCONNECTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub struct Proxy {
    hidraw: HidrawDevice,
    uhid: UhidDevice,
    mapping: Arc<RwLock<MappingConfig>>,
    active_config: Option<ActiveConfig>,
    report_cache: FeatureReportCache,
    codec: CodecPipeline,
    source_kind: SonyDeviceKind,
    output_device_config: String,
    force_audio_haptics: bool,
    keyboard: crate::keyboard::KeyboardDevice,
    last_snapshot: Option<crate::model::GamepadState>,
    last_output: Option<crate::model::GamepadState>,
    last_frame: Option<ControllerFrame>,
    repeat_input: Option<RepeatInput>,
    physical_output_state: PhysicalOutputState,
    controls: output::ControlQueue,
    output_stats: output::ControlOutputStats,
    live_haptics: LiveHaptics,
    speaker_active: bool,
    physical_set_report_unsupported_warned: HashSet<u8>,
    runtimes: MappingRuntimes,
}

struct CachedReport {
    source: CachedReportSource,
    data: Vec<u8>,
}

enum CachedReportSource {
    PhysicalCache,
    TargetFallback,
}

impl Proxy {
    fn get_cached_report(&self, rtype: u8, report_id: u8) -> Option<CachedReport> {
        if rtype != crate::uhid::UHID_FEATURE_REPORT {
            return None;
        }
        if let Some(data) = self.report_cache.get(report_id) {
            return Some(CachedReport {
                source: CachedReportSource::PhysicalCache,
                data: data.to_vec(),
            });
        }
        self.codec
            .target
            .fallback_feature_report(report_id, self.report_cache.declared_size(report_id))
            .map(|data| CachedReport {
                source: CachedReportSource::TargetFallback,
                data,
            })
    }

    pub(crate) fn new(hidraw: HidrawDevice, init: ProxyInit) -> Self {
        let ProxyInit {
            uhid,
            keyboard,
            mapping,
            active_config,
            report_cache,
            codec,
            source_kind,
            output_device_config,
            force_audio_haptics,
        } = init;
        let repeat_input = RepeatInput::from_env(codec);
        let mut physical_output_state = PhysicalOutputState::default();
        if codec.physical == crate::codec::PhysicalCodec::Ds5Bt {
            physical_output_state.ds5_bt_haptics_buffer = bt_haptics_buffer_from_env()
                .expect("haptics environment was validated at daemon startup");
            info!(
                "Bluetooth haptics buffer: value={}",
                physical_output_state.ds5_bt_haptics_buffer
            );
        }
        let runtimes = {
            let mapping = mapping.read().unwrap();
            MappingRuntimes::from_mapping(&mapping)
        };
        Self {
            hidraw,
            uhid,
            mapping,
            active_config,
            report_cache,
            codec,
            source_kind,
            output_device_config,
            force_audio_haptics,
            keyboard,
            last_snapshot: None,
            last_output: None,
            last_frame: None,
            repeat_input,
            physical_output_state,
            controls: output::ControlQueue::default(),
            output_stats: output::ControlOutputStats::default(),
            live_haptics: LiveHaptics::default(),
            speaker_active: false,
            physical_set_report_unsupported_warned: HashSet::new(),
            runtimes,
        }
    }

    pub(crate) fn into_hidraw(self) -> HidrawDevice {
        self.hidraw
    }

    fn apply_active_config(
        &mut self,
        active_config: ActiveConfig,
    ) -> Result<ConfigApply, (&'static str, String)> {
        let cfg = match active_config.parse() {
            Ok(cfg) => cfg,
            Err(e) => {
                return Err(("load-failed", e));
            }
        };
        if let Err(e) = crate::config::validate(&cfg) {
            return Err(("validation-failed", e));
        }
        let new_mapping = match cfg.to_mapping_config() {
            Ok(m) => {
                // warn for missing button sections
                for name in crate::config::ALL_BUTTON_NAMES {
                    if !cfg.buttons.contains_key(*name) {
                        debug!("button not configured; using passthrough: button={name}");
                    }
                }
                warn_ignored_edge_passthroughs(&cfg, self.source_kind, self.codec.target);
                m
            }
            Err(e) => {
                return Err(("mapping-failed", e));
            }
        };
        if cfg.output_device != self.output_device_config {
            info!(
                "virtual HID target change requested: previous={}, requested={}",
                self.output_device_config, cfg.output_device
            );
            return Ok(ConfigApply::RebuildTarget);
        }
        let new_runtimes = MappingRuntimes::from_mapping(&new_mapping);
        if cfg.force_audio_haptics && !self.force_audio_haptics {
            self.select_audio_haptics()
                .map_err(|e| ("haptics-failed", e.to_string()))?;
        }
        self.force_audio_haptics = cfg.force_audio_haptics;
        *self.mapping.write().unwrap() = new_mapping;
        info!(
            "config applied: source={}",
            EscapedLogValue(active_config.source())
        );
        self.active_config = Some(active_config);
        self.last_snapshot = None;
        self.last_output = None;
        self.last_frame = None;
        if let Some(repeat) = self.repeat_input.as_mut() {
            repeat.clear();
        }
        self.keyboard.sync(&HashSet::new());
        self.runtimes = new_runtimes;
        Ok(ConfigApply::Applied)
    }

    fn log_button_diff(
        &mut self,
        snapshot: &crate::model::GamepadState,
        output: &crate::model::GamepadState,
    ) {
        let mut phys_changes: Vec<String> = Vec::new();
        let prev = self.last_snapshot.as_ref();

        for btn in ALL_BUTTONS.iter() {
            let now = snapshot.button(*btn);
            let was = prev.is_some_and(|p| p.button(*btn));
            if now != was {
                phys_changes.push(format!("{}{}", if now { "+" } else { "-" }, btn.name()));
            }
        }

        if !phys_changes.is_empty() {
            let mut out_names: Vec<&str> = Vec::new();
            for btn in ALL_BUTTONS.iter() {
                if output.button(*btn) {
                    out_names.push(btn.name());
                }
            }
            let out_display = if out_names.is_empty() {
                "[none]".to_string()
            } else {
                out_names.join(" ")
            };
            debug!(
                "controller button changes: buttons=[{}]",
                phys_changes.join(" ")
            );
            debug!("virtual buttons active: buttons=[{out_display}]");
        }

        self.last_snapshot = Some(snapshot.clone());
        self.last_output = Some(output.clone());
    }

    fn encode_frame(
        &mut self,
        frame: &ControllerFrame,
        now: Instant,
        timer_tick: bool,
        seq: u8,
    ) -> Vec<u8> {
        let pipeline = {
            let mapping = self.mapping.read().unwrap();
            if timer_tick {
                transform_timer(frame, &mapping, &mut self.runtimes, now)
            } else {
                transform(frame, &mapping, &mut self.runtimes, now)
            }
        };

        self.keyboard.sync(&pipeline.keyboard);

        let mut output_frame = frame.clone();
        output_frame.state = pipeline.state.clone();
        let out = self
            .codec
            .target
            .encode_input(&output_frame, seq)
            .expect("DS5 USB source should encode to selected USB target");
        if self.codec.target == TargetCodec::Ds4Usb {
            trace!("DS4 input bytes: range=0..16, data={:02x?}", &out[..16]);
            trace!("DS4 input bytes: range=16..32, data={:02x?}", &out[16..32]);
        }
        let mut button_names = Vec::new();
        for button in ALL_BUTTONS {
            if pipeline.state.button(*button) {
                button_names.push(button.name());
            }
        }
        trace!(
            "virtual buttons active: buttons=[{}]",
            button_names.join(" ")
        );
        self.log_button_diff(&pipeline.physical_snapshot, &pipeline.state);
        out.to_vec()
    }

    fn haptics_device(&self) -> Option<crate::control::HapticsDevice> {
        use crate::control::HapticsDevice;
        if self.codec.physical != crate::codec::PhysicalCodec::Ds5Bt {
            return None;
        }
        match (self.codec.target, self.source_kind) {
            (TargetCodec::Ds5UsbForced, _) => Some(HapticsDevice::DualSense),
            (_, SonyDeviceKind::DualSense) => Some(HapticsDevice::DualSense),
            (_, SonyDeviceKind::DualSenseEdge) => Some(HapticsDevice::DualSenseEdge),
        }
    }

    fn next_timing_deadline(&self) -> Option<Instant> {
        self.runtimes
            .next_deadline()
            .into_iter()
            .chain(
                self.repeat_input
                    .as_ref()
                    .and_then(RepeatInput::next_deadline),
            )
            .chain(self.live_haptics.next_deadline())
            .chain(self.controls.bt_deadline(self.codec.physical))
            .min()
    }

    fn arm_timing_timer(timer: &TimerFd, deadline: Option<Instant>) -> Result<(), String> {
        let Some(deadline) = deadline else {
            return timer
                .unset()
                .map_err(|error| format!("failed to disarm timing timer: {error}"));
        };
        let delay = one_shot_delay(deadline, Instant::now());
        timer
            .set(
                Expiration::OneShot(delay.into()),
                TimerSetTimeFlags::empty(),
            )
            .map_err(|error| format!("failed to arm timing timer: {error}"))
    }

    fn handle_timing_tick(&mut self, seq: &mut u8, now: Instant) -> io::Result<()> {
        let haptics_active = self.live_haptics.next_deadline().is_some();
        self.handle_haptics_tick(now);
        if haptics_active && DISCONNECTED.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        if self
            .controls
            .bt_deadline(self.codec.physical)
            .is_some_and(|at| at <= now)
        {
            if let Err(error) = self.flush_bt_controls(now) {
                warn!("failed to send pending Bluetooth control: {error}");
                if is_disconnect_io_error(&error) {
                    return Ok(());
                }
            }
        }
        let runtime_due = self
            .runtimes
            .next_deadline()
            .is_some_and(|deadline| deadline <= now);
        let repeat_due = self
            .repeat_input
            .as_ref()
            .and_then(RepeatInput::next_deadline)
            .is_some_and(|deadline| deadline <= now);
        if !runtime_due && !repeat_due {
            return Ok(());
        }

        let updated_report = if runtime_due {
            let frame = self.last_frame.clone().ok_or_else(|| {
                io::Error::other("timing runtime is active without a cached controller frame")
            })?;
            if self.repeat_input.is_none() {
                *seq = seq.wrapping_add(1);
            }
            Some(self.encode_frame(&frame, now, true, *seq))
        } else {
            None
        };

        if let Some(repeat) = self.repeat_input.as_mut() {
            if let Some(report) = updated_report.as_deref() {
                repeat.store_runtime(report);
            }
            if let Some(report) = repeat.prepare_report(now, seq) {
                self.uhid.send_input(report)?;
            }
        } else if let Some(report) = updated_report {
            self.uhid.send_input(&report)?;
        }
        Ok(())
    }

    fn clear_timing_state(&mut self) {
        self.controls = output::ControlQueue::default();
        self.stop_live_haptics();
        self.last_frame = None;
        if let Some(repeat) = self.repeat_input.as_mut() {
            repeat.clear();
        }
        let mapping = self.mapping.read().unwrap();
        self.runtimes = MappingRuntimes::from_mapping(&mapping);
        self.keyboard.sync(&HashSet::new());
    }

    pub fn run(
        &mut self,
        shutdown: &ShutdownSignal,
        control: &mut ControlServer,
        switch: &mut Option<PendingRequest>,
    ) -> ExitReason {
        DISCONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);

        let mut control_state = control.state();
        if self.force_audio_haptics {
            if let Err(error) = self.select_audio_haptics() {
                if is_disconnect_io_error(&error) {
                    return ExitReason::DeviceGone;
                }
                if switch.is_some() {
                    error!("could not apply requested audio haptics mode: {error}");
                    return ExitReason::FatalError;
                }
                warn!("could not enable forced audio haptics: {error}; continuing with game-controlled haptics");
                self.force_audio_haptics = false;
                control_state.needs_config = true;
            }
        }

        let ep_fd = match Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC) {
            Ok(fd) => fd,
            Err(e) => {
                error!("failed to create epoll instance: {e}");
                return ExitReason::FatalError;
            }
        };
        let timing_timer = match TimerFd::new(ClockId::CLOCK_MONOTONIC, TimerFlags::TFD_CLOEXEC) {
            Ok(timer) => timer,
            Err(error) => {
                error!("failed to create monotonic timing timer: {error}");
                return ExitReason::FatalError;
            }
        };

        let hidraw_event = EpollEvent::new(
            EpollFlags::EPOLLIN | EpollFlags::EPOLLERR | EpollFlags::EPOLLHUP,
            1,
        );
        if let Err(e) = ep_fd.add(self.hidraw.as_fd(), hidraw_event) {
            error!("failed to register hidraw fd with epoll: {e}");
            return ExitReason::FatalError;
        }

        let uhid_event = EpollEvent::new(
            EpollFlags::EPOLLIN | EpollFlags::EPOLLERR | EpollFlags::EPOLLHUP,
            2,
        );
        if let Err(e) = ep_fd.add(self.uhid.as_fd(), uhid_event) {
            error!("failed to register UHID fd with epoll: {e}");
            return ExitReason::FatalError;
        }

        let control_event = EpollEvent::new(EpollFlags::EPOLLIN, 3);
        if let Err(e) = ep_fd.add(control.as_fd(), control_event) {
            error!("failed to register control socket with epoll: {e}");
            return ExitReason::FatalError;
        }

        let shutdown_event = EpollEvent::new(EpollFlags::EPOLLIN, 4);
        if let Err(e) = ep_fd.add(shutdown.as_fd(), shutdown_event) {
            error!("failed to register shutdown signal fd with epoll: {e}");
            return ExitReason::FatalError;
        }

        let timing_event = EpollEvent::new(
            EpollFlags::EPOLLIN | EpollFlags::EPOLLERR | EpollFlags::EPOLLHUP,
            5,
        );
        if let Err(error) = ep_fd.add(timing_timer.as_fd(), timing_event) {
            error!("failed to register timing timer with epoll: {error}");
            return ExitReason::FatalError;
        }

        let haptics_device = self.haptics_device();
        let pcm_receiver = if haptics_device.is_some() {
            match crate::control::haptics::PcmReceiver::bind(control.runtime_dir()) {
                Ok(receiver) => {
                    match ep_fd.add(receiver.as_fd(), EpollEvent::new(EpollFlags::EPOLLIN, 6)) {
                        Ok(()) => Some(receiver),
                        Err(error) => {
                            error!("Bluetooth PCM socket registration failed: {error}");
                            None
                        }
                    }
                }
                Err(error) => {
                    error!("Bluetooth PCM socket unavailable: {error}");
                    None
                }
            }
        } else {
            None
        };
        if switch.is_some() {
            control_state.needs_config = false;
        }
        control_state.uhid_ready = true;
        control_state.bt_haptics = pcm_receiver.as_ref().and(haptics_device);
        control.set_state(control_state);
        if let Some(pending) = switch.take() {
            control.reply_ok(pending.client.as_raw_fd(), &pending.request);
        }
        info!("proxy started");

        let mut seq: u8 = 0;
        let mut events = [EpollEvent::empty(); 8];

        let mut exit_reason = 'run: loop {
            // Pending USB work needs another turn even if the game stops writing.
            let timeout = if self.controls.has_usb_work(self.codec.physical) {
                EpollTimeout::ZERO
            } else {
                EpollTimeout::NONE
            };
            match ep_fd.wait(&mut events, timeout) {
                Ok(n) => {
                    for ev in events.iter().take(n) {
                        let fd_num = ev.data();
                        let failure = EpollFlags::EPOLLERR | EpollFlags::EPOLLHUP;

                        if fd_num == 1 {
                            if ev.events().intersects(failure) {
                                warn!("hidraw fd reported a poll failure");
                                info!("controller disconnected");
                                break 'run ExitReason::DeviceGone;
                            }
                            if let Err(e) = self.handle_hidraw_input(&mut seq) {
                                error!("hidraw event handler failed: {e}");
                                break 'run ExitReason::FatalError;
                            }
                            if DISCONNECTED.load(std::sync::atomic::Ordering::SeqCst) {
                                break 'run ExitReason::DeviceGone;
                            }
                        } else if fd_num == 2 {
                            if ev.events().intersects(failure) {
                                error!("UHID fd reported a poll failure");
                                break 'run ExitReason::FatalError;
                            }
                            if let Err(e) = self.handle_uhid_event() {
                                error!("UHID event handler failed: {e}");
                                break 'run ExitReason::FatalError;
                            }
                            if DISCONNECTED.load(std::sync::atomic::Ordering::SeqCst) {
                                break 'run ExitReason::DeviceGone;
                            }
                        } else if fd_num == 3 {
                            if ev.events().intersects(failure) {
                                error!("control socket fd reported a poll failure");
                                break 'run ExitReason::FatalError;
                            }
                            match self.handle_control_requests(control) {
                                Ok(Some(pending)) => break 'run ExitReason::ConfigChanged(pending),
                                Ok(None) => {}
                                Err(e) => {
                                    error!("control socket event handler failed: {e}");
                                    break 'run ExitReason::FatalError;
                                }
                            }
                            if DISCONNECTED.load(std::sync::atomic::Ordering::SeqCst) {
                                break 'run ExitReason::DeviceGone;
                            }
                        } else if fd_num == 4 {
                            if ev.events().intersects(failure) {
                                error!("shutdown signal fd reported a poll failure");
                                break 'run ExitReason::FatalError;
                            }
                            break 'run match shutdown.consume() {
                                Ok(true) => ExitReason::UserShutdown,
                                Ok(false) => {
                                    error!(
                                        "shutdown signal fd was readable but contained no signal"
                                    );
                                    ExitReason::FatalError
                                }
                                Err(e) => {
                                    error!("failed to read shutdown signal: {e}");
                                    ExitReason::FatalError
                                }
                            };
                        } else if fd_num == 6 {
                            if let Some(receiver) = &pcm_receiver {
                                let now = Instant::now();
                                if let Err(error) = receiver.drain(|samples| {
                                    self.live_haptics.push(samples, now);
                                }) {
                                    error!("Bluetooth PCM receive failed: {error}");
                                }
                            }
                        } else if fd_num == 5 {
                            if ev.events().intersects(failure) {
                                error!("timing timer fd reported a poll failure");
                                break 'run ExitReason::FatalError;
                            }
                            if let Err(error) = timing_timer.wait() {
                                error!("failed to consume timing timer expiration: {error}");
                                break 'run ExitReason::FatalError;
                            }
                        } else {
                            error!("unknown epoll event token: token={fd_num}");
                            break 'run ExitReason::FatalError;
                        }
                    }
                }
                Err(nix::errno::Errno::EINTR) => continue,
                Err(e) => {
                    error!("epoll wait failed: {e}");
                    break 'run ExitReason::FatalError;
                }
            }
            // A deadline can pass while the current batch of fd events is being handled.
            let mut deadline = self.next_timing_deadline();
            if deadline.is_some_and(|at| at <= Instant::now()) {
                if let Err(error) = self.handle_timing_tick(&mut seq, Instant::now()) {
                    error!("timing event handler failed: {error}");
                    break 'run ExitReason::FatalError;
                }
                if DISCONNECTED.load(std::sync::atomic::Ordering::SeqCst) {
                    break 'run ExitReason::DeviceGone;
                }
                deadline = self.next_timing_deadline();
            }
            // All ready inputs and due timers have run before this synchronous write.
            if self.controls.has_usb_work(self.codec.physical) {
                if let Err(error) = self.flush_one_usb_write() {
                    warn!("failed to send queued USB output: {error}");
                    if is_disconnect_io_error(&error) {
                        break 'run ExitReason::DeviceGone;
                    }
                }
            }
            if let Err(error) = Self::arm_timing_timer(&timing_timer, deadline) {
                error!("{error}");
                break 'run ExitReason::FatalError;
            }
        };

        if let ExitReason::ConfigChanged(pending) = &exit_reason {
            // The next UHID session reuses this controller and may only support DS4 output.
            if let Err(error) = self.reset_triggers_for_rebuild() {
                warn!("failed to release adaptive triggers before device recreation: {error}");
                if is_disconnect_io_error(&error) {
                    control.reply_error(
                        pending.client.as_raw_fd(),
                        "not-ready",
                        "controller session ended",
                    );
                    exit_reason = ExitReason::DeviceGone;
                }
            }
        }
        if matches!(exit_reason, ExitReason::DeviceGone) {
            self.live_haptics = LiveHaptics::default();
        }
        self.clear_timing_state();
        info!("proxy stopped");
        exit_reason
    }

    fn handle_control_requests(
        &mut self,
        control: &mut ControlServer,
    ) -> io::Result<Option<PendingRequest>> {
        for pending in control.drain_requests()? {
            let result = match &pending.request {
                ControlRequest::SwitchConfig(active_config) => {
                    info!(
                        "control request received: action=switch-config, source={}",
                        EscapedLogValue(active_config.source())
                    );
                    self.apply_active_config(active_config.clone())
                }
            };
            match result {
                Ok(ConfigApply::RebuildTarget) => {
                    control.set_state(crate::control::ControlState {
                        uhid_ready: false,
                        bt_haptics: None,
                        ..control.state()
                    });
                    return Ok(Some(pending));
                }
                Ok(ConfigApply::Applied) => {
                    control.reply_ok(pending.client.as_raw_fd(), &pending.request);
                    let mut state = control.state();
                    state.needs_config = false;
                    control.set_state(state);
                }
                Err((code, _detail)) => {
                    error!("control request failed: code={code}");
                    control.reply_error(
                        pending.client.as_raw_fd(),
                        code,
                        public_control_error_message(code),
                    );
                }
            }
        }
        Ok(None)
    }

    fn handle_hidraw_input(&mut self, seq: &mut u8) -> io::Result<()> {
        self.hidraw.re_restrict_self();
        let input_report_size = self.codec.source.input_report_size();
        let mut buf = vec![0u8; input_report_size];

        // Proxy owns physical hidraw reads; SourceCodec owns the byte format.
        // Keep transport-specific input parsing out of the event loop.
        loop {
            match self.hidraw.read_input(&mut buf) {
                Ok(0) => {
                    warn!("failed to read input report: end of file");
                    info!("controller disconnected");
                    DISCONNECTED.store(true, std::sync::atomic::Ordering::SeqCst);
                    break;
                }
                Ok(n) if n >= input_report_size => {
                    let frame = match self.codec.source.decode_input(&buf[..n]) {
                        Ok(frame) => frame,
                        Err(CodecError::NonControllerInput) => continue,
                        Err(_) => {
                            warn!(
                                "failed to decode source input report; frame dropped: source={:?}, size={}, report_id={}",
                                self.codec.source,
                                n,
                                report_id_label(&buf[..n])
                            );
                            continue;
                        }
                    };
                    *seq = seq.wrapping_add(1);
                    let now = Instant::now();
                    self.last_frame = Some(frame.clone());
                    let out_report = self.encode_frame(&frame, now, false, *seq);

                    if let Some(repeat) = self.repeat_input.as_mut() {
                        // In repeat mode, physical BT frames update the latest target report only.
                        // The repeat scheduler is the sole UHID input sender, so the configured
                        // rate is an output cadence instead of "physical rate + repeat rate".
                        repeat.store_source(&out_report, now);
                    } else {
                        self.uhid.send_input(&out_report)?;
                    }
                }
                Ok(n) => {
                    trace!(
                        "short source input report ignored: source={:?}, size={n}, minimum_size={}, report_id={}",
                        self.codec.source,
                        input_report_size,
                        report_id_label(&buf[..n])
                    );
                    continue;
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(ref e) if is_disconnect_io_error(e) => {
                    warn!("failed to read input report: {e}");
                    info!("controller disconnected");
                    DISCONNECTED.store(true, std::sync::atomic::Ordering::SeqCst);
                    break;
                }
                Err(e) => {
                    error!("failed to read input report: {e}");
                    return Err(e);
                }
            }
        }
        Ok(())
    }
}

fn one_shot_delay(deadline: Instant, now: Instant) -> Duration {
    let delay = deadline.saturating_duration_since(now);
    if delay.is_zero() {
        Duration::from_nanos(1)
    } else {
        delay
    }
}

fn public_control_error_message(code: &str) -> &'static str {
    match code {
        "load-failed" => "configuration load failed",
        "validation-failed" => "configuration validation failed",
        "haptics-failed" => "failed to select audio haptics on controller",
        "mapping-failed" => "configuration mapping failed",
        _ => "control request failed",
    }
}

pub(crate) fn warn_ignored_edge_passthroughs(
    cfg: &crate::config::Config,
    source_kind: SonyDeviceKind,
    target: TargetCodec,
) {
    if source_kind != SonyDeviceKind::DualSenseEdge {
        return;
    }
    if matches!(target, TargetCodec::Ds5UsbAuto) {
        return;
    }

    for name in ["left_paddle", "right_paddle", "left_fn", "right_fn"] {
        let remap = cfg
            .buttons
            .get(name)
            .and_then(|button| button.remap.as_deref());
        if remap.is_none() || remap == Some("passthrough") {
            warn!("passthrough source may be ignored by target: source={name}");
        }
    }
}

fn is_disconnect_io_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EIO | libc::ENODEV | libc::ENXIO)
    )
}

fn report_id_label(data: &[u8]) -> String {
    match data.first() {
        Some(report_id) => format!("0x{report_id:02x}"),
        None => "none".to_string(),
    }
}

fn hex_prefix(data: &[u8], max_len: usize) -> String {
    let shown = data.len().min(max_len);
    let mut out = String::with_capacity(shown * 3 + 16);
    for (i, byte) in data[..shown].iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&format!("{byte:02x}"));
    }
    if shown < data.len() {
        out.push_str(" ...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsRawFd, OwnedFd};

    use nix::sys::socket::{recv, send, socketpair, AddressFamily, MsgFlags, SockFlag, SockType};

    use crate::codec::{PhysicalCodec, SourceCodec};
    use crate::mapping::TurboConfig;
    use crate::uhid::UhidEventType;

    // Event handlers share the process-wide disconnect flag, like the single production loop.
    static EVENT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    impl Proxy {
        // One game report followed by the physical dispatch phase of the same turn.
        pub(super) fn submit_bt_turn(&mut self, data: &[u8], now: Instant) -> io::Result<()> {
            self.submit_control(data, now)?;
            self.flush_bt_controls(now)
        }
    }

    fn packet_pair() -> (OwnedFd, OwnedFd) {
        socketpair(
            AddressFamily::Unix,
            SockType::SeqPacket,
            None,
            SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        )
        .unwrap()
    }

    fn send_test_packet(fd: &OwnedFd, packet: &[u8]) {
        assert_eq!(
            send(fd.as_raw_fd(), packet, MsgFlags::MSG_NOSIGNAL).unwrap(),
            packet.len()
        );
    }

    fn output_event(data: &[u8]) -> Vec<u8> {
        let mut event = vec![0; 4103];
        event[..4].copy_from_slice(&6u32.to_le_bytes());
        event[4..4 + data.len()].copy_from_slice(data);
        event[4100..4102].copy_from_slice(&(data.len() as u16).to_le_bytes());
        event[4102] = 1;
        event
    }

    fn frame_with(buttons: &[crate::model::Button]) -> ControllerFrame {
        let mut raw = [0u8; 64];
        raw[0] = 0x01;
        raw[8] = 8;
        let mut frame = SourceCodec::Ds5Usb.decode_input(&raw).unwrap();
        for button in buttons {
            frame.state.set_button(*button, true);
        }
        frame
    }

    fn test_proxy(mapping: MappingConfig) -> (Proxy, OwnedFd) {
        let hidraw_file = std::fs::File::open("/dev/null").unwrap();
        let hidraw = HidrawDevice::from_test_fd(OwnedFd::from(hidraw_file));
        let (init, receiver) = test_proxy_init(mapping);
        (Proxy::new(hidraw, init), receiver)
    }

    fn test_proxy_init(mapping: MappingConfig) -> (ProxyInit, OwnedFd) {
        let (uhid_fd, receiver) = packet_pair();
        let codec = CodecPipeline {
            source: SourceCodec::Ds5Usb,
            physical: PhysicalCodec::Ds5Usb,
            target: TargetCodec::Ds5UsbAuto,
        };
        (
            ProxyInit {
                uhid: UhidDevice::from_test_fd(uhid_fd),
                keyboard: crate::keyboard::KeyboardDevice::dummy(),
                mapping: Arc::new(RwLock::new(mapping)),
                active_config: None,
                report_cache: FeatureReportCache::default(),
                codec,
                source_kind: SonyDeviceKind::DualSense,
                output_device_config: "auto".to_string(),
                force_audio_haptics: false,
            },
            receiver,
        )
    }

    fn prime_runtime_and_repeat(proxy: &mut Proxy, frame: &ControllerFrame, start: Instant) {
        proxy.last_frame = Some(frame.clone());
        let report = proxy.encode_frame(frame, start, false, 1);
        let mut repeat = RepeatInput::with_test_interval(Duration::from_millis(1));
        repeat.store_source(&report, start);
        proxy.repeat_input = Some(repeat);
        assert_eq!(proxy.next_timing_deadline(), Some(start));
    }

    fn receive_uhid_packet(receiver: &OwnedFd) -> Option<Vec<u8>> {
        let mut packet = vec![0u8; crate::uhid::UHID_EVENT_SIZE];
        match recv(receiver.as_raw_fd(), &mut packet, MsgFlags::MSG_DONTWAIT) {
            Ok(size) => {
                packet.truncate(size);
                Some(packet)
            }
            Err(nix::errno::Errno::EAGAIN) => None,
            Err(error) => panic!("failed to receive test UHID packet: {error}"),
        }
    }

    fn assert_one_input_packet_then_empty(receiver: &OwnedFd) {
        let packet = receive_uhid_packet(receiver).expect("one UHID input packet");
        assert!(packet.len() >= 6);
        assert_eq!(
            u32::from_le_bytes(packet[0..4].try_into().unwrap()),
            UhidEventType::Input2 as u32
        );
        let report_size = u16::from_le_bytes(packet[4..6].try_into().unwrap()) as usize;
        assert_eq!(packet.len(), 6 + report_size);
        assert!(receive_uhid_packet(receiver).is_none());
    }

    fn turbo_mapping() -> MappingConfig {
        MappingConfig {
            turbo_configs: vec![TurboConfig {
                src: crate::model::Button::Cross,
                interval_ms: 10,
                delay_ms: 0,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn untrusted_log_values_escape_control_characters() {
        assert_eq!(
            EscapedLogValue("/tmp/config\nforged\t\"entry\"").to_string(),
            "\"/tmp/config\\nforged\\t\\\"entry\\\"\""
        );
    }

    #[test]
    fn elapsed_one_shot_deadline_arms_with_a_positive_delay() {
        let now = Instant::now();
        assert_eq!(one_shot_delay(now, now), Duration::from_nanos(1));
        assert_eq!(
            one_shot_delay(now + Duration::from_millis(4), now),
            Duration::from_millis(4)
        );
    }

    #[test]
    fn late_runtime_and_repeat_deadlines_send_one_proxy_report_per_turn() {
        let start = Instant::now();
        let (mut proxy, receiver) = test_proxy(turbo_mapping());
        let frame = frame_with(&[crate::model::Button::Cross]);
        prime_runtime_and_repeat(&mut proxy, &frame, start);

        let late = start + Duration::from_secs(2) + Duration::from_millis(3);
        let mut seq = 1;
        proxy.handle_timing_tick(&mut seq, late).unwrap();
        assert!(proxy
            .runtimes
            .next_deadline()
            .is_some_and(|deadline| deadline > late));
        assert!(proxy
            .repeat_input
            .as_ref()
            .and_then(RepeatInput::next_deadline)
            .is_some_and(|deadline| deadline > late));

        // A duplicate readiness observation in the same turn cannot emit again.
        proxy.handle_timing_tick(&mut seq, late).unwrap();
        assert_one_input_packet_then_empty(&receiver);
    }

    #[test]
    fn usb_output_burst_yields_for_input_between_physical_writes() {
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        DISCONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let (mut proxy, uhid) = test_proxy(MappingConfig::default());
        let (physical, controller) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);

        let mut light = [0; 64];
        light[..3].copy_from_slice(&[2, 0, 4]);
        let mut trigger = [0; 64];
        trigger[..2].copy_from_slice(&[2, 4]);
        send_test_packet(&uhid, &output_event(&light));
        trigger[11] = 0x26;
        send_test_packet(&uhid, &output_event(&trigger));
        light[45] = 32;
        send_test_packet(&uhid, &output_event(&light));
        trigger[11] = 0x05;
        send_test_packet(&uhid, &output_event(&trigger));

        proxy.handle_uhid_event().unwrap();
        assert!(receive_uhid_packet(&controller).is_none());
        proxy.flush_one_usb_write().unwrap();
        assert_eq!(receive_uhid_packet(&controller).unwrap(), light);
        assert!(receive_uhid_packet(&controller).is_none());

        let mut input = [0; 64];
        input[0] = 1;
        for r2 in [255, 0] {
            input[6] = r2;
            input[9] = if r2 == 0 { 0 } else { 8 };
            send_test_packet(&controller, &input);
        }
        proxy.handle_hidraw_input(&mut 0).unwrap();
        for r2 in [255, 0] {
            let packet = receive_uhid_packet(&uhid).unwrap();
            assert_eq!(&packet[..6], &[12, 0, 0, 0, 64, 0]);
            assert_eq!(packet[6 + 6], r2);
        }
        proxy.flush_one_usb_write().unwrap();
        assert_eq!(receive_uhid_packet(&controller).unwrap(), trigger);
        assert!(!proxy.controls.has_usb_work(proxy.codec.physical));
    }

    #[test]
    fn usb_mixed_light_and_rumble_both_progress_during_continuous_output() {
        let (mut proxy, uhid) = test_proxy(MappingConfig::default());
        let (physical, controller) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        // GTA V Enhanced alternates these flags. Both touch haptics mode.
        let mut light = [0; 64];
        light[..3].copy_from_slice(&[2, 2, 4]);
        let mut rumble = [0; 64];
        rumble[..2].copy_from_slice(&[2, 3]);
        for turn in 0..8 {
            for i in 0..8 {
                light[45] = turn * 8 + i;
                rumble[3] = light[45];
                send_test_packet(&uhid, &output_event(&light));
                send_test_packet(&uhid, &output_event(&rumble));
            }
            proxy.handle_uhid_event().unwrap();
            proxy.flush_one_usb_write().unwrap();
            let packet = receive_uhid_packet(&controller).unwrap();
            assert_eq!(packet[2], if turn % 2 == 0 { 4 } else { 0 });
            assert!(receive_uhid_packet(&controller).is_none());
        }
        let mut last = Vec::new();
        while proxy.controls.has_usb_work(proxy.codec.physical) {
            proxy.flush_one_usb_write().unwrap();
            last.push(receive_uhid_packet(&controller).unwrap());
        }
        assert_eq!(last, [light.to_vec(), rumble.to_vec()]);
    }

    #[test]
    fn exhausted_bt_budget_preserves_progress_for_overlapping_controls() {
        let (mut proxy, uhid, controller, _) = busy_bt_proxy();
        let mut light = [0; 64];
        light[..3].copy_from_slice(&[2, 2, 4]);
        let mut rumble = [0; 64];
        rumble[..2].copy_from_slice(&[2, 3]);
        for turn in 0..8 {
            for i in 0..4 {
                light[45] = turn * 4 + i;
                rumble[3] = light[45];
                send_test_packet(&uhid, &output_event(&light));
                send_test_packet(&uhid, &output_event(&rumble));
            }
            proxy.handle_uhid_event().unwrap();
            assert!(receive_uhid_packet(&controller).is_none());
            let due = proxy.next_timing_deadline().unwrap();
            proxy.handle_timing_tick(&mut 0, due).unwrap();
            let report = receive_uhid_packet(&controller).unwrap();
            assert_eq!(report[4], if turn % 2 == 0 { 4 } else { 0 });
            assert!(receive_uhid_packet(&controller).is_none());
        }
        for expected in [light, rumble] {
            let due = proxy.next_timing_deadline().unwrap();
            proxy.handle_timing_tick(&mut 0, due).unwrap();
            assert_eq!(
                &receive_uhid_packet(&controller).unwrap()[3..66],
                &expected[1..]
            );
        }
        assert!(proxy.next_timing_deadline().is_none());
    }

    #[test]
    fn usb_opaque_reports_and_feature_writes_preserve_order() {
        let (mut proxy, uhid) = test_proxy(MappingConfig::default());
        let (physical, controller) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        let mut light = [0; 64];
        light[..3].copy_from_slice(&[2, 0, 4]);
        let mut newer = light;
        newer[45] = 80;
        let short = [2, 4, 0];
        let mut vendor = [42; 64];
        vendor[..3].copy_from_slice(&[2, 4, 128]);
        let reports = [&light[..], &short, &newer, &vendor, &light];
        for data in reports {
            send_test_packet(&uhid, &output_event(data));
        }
        send_test_packet(&uhid, &[13, 0, 0, 0, 7, 0, 0, 0, 8, 0, 1, 0, 8]);
        send_test_packet(&uhid, &output_event(&newer));
        proxy.handle_uhid_event().unwrap();
        for data in reports {
            proxy.handle_uhid_event().unwrap();
            proxy.flush_one_usb_write().unwrap();
            assert_eq!(receive_uhid_packet(&controller).unwrap(), data);
        }
        assert!(receive_uhid_packet(&uhid).is_none());
        // The socket-backed physical device rejects HIDIOCSFEATURE.
        assert!(proxy.flush_one_usb_write().is_err());
        assert_eq!(
            receive_uhid_packet(&uhid).unwrap(),
            [14, 0, 0, 0, 7, 0, 0, 0, 1, 0]
        );
        proxy.handle_uhid_event().unwrap();
        proxy.flush_one_usb_write().unwrap();
        assert_eq!(receive_uhid_packet(&controller).unwrap(), newer);
    }

    #[test]
    fn due_repeat_runs_between_the_32nd_and_33rd_uhid_events() {
        use crate::control::ControlState;
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        let (mut proxy, uhid) = test_proxy(MappingConfig::default());
        let (physical, _peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        prime_runtime_and_repeat(&mut proxy, &frame_with(&[]), Instant::now());

        for _ in 0..31 {
            send_test_packet(&uhid, &(UhidEventType::Open as u32).to_le_bytes());
        }
        for id in [32, 33] {
            send_test_packet(&uhid, &[9, 0, 0, 0, id, 0, 0, 0, 9, 0]);
        }
        send_test_packet(&uhid, &(UhidEventType::Stop as u32).to_le_bytes());

        let dir = std::env::temp_dir().join(format!("proxy-uhid-batch-{}", std::process::id()));
        let mut server = ControlServer::bind(
            &dir,
            ControlState {
                uhid_ready: false,
                needs_config: false,
                bt_haptics: None,
            },
        )
        .unwrap();
        assert!(matches!(
            proxy.run(&ShutdownSignal::new().unwrap(), &mut server, &mut None),
            ExitReason::FatalError
        ));
        // No timerfd was armed before the first batch. Its due repeat must run
        // after the first reply and before the second batch reaches STOP.
        for (kind, id) in [
            (UhidEventType::GetReportReply, Some(32u32)),
            (UhidEventType::Input2, None),
            (UhidEventType::GetReportReply, Some(33u32)),
        ] {
            let packet = receive_uhid_packet(&uhid).unwrap();
            assert_eq!(&packet[..4], &(kind as u32).to_le_bytes());
            if let Some(id) = id {
                assert_eq!(&packet[4..8], &id.to_le_bytes());
            }
        }
        assert!(receive_uhid_packet(&uhid).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn config_switch_discards_old_runtime_and_repeat_emissions() {
        let start = Instant::now();
        let (mut proxy, receiver) = test_proxy(turbo_mapping());
        let frame = frame_with(&[crate::model::Button::Cross]);
        prime_runtime_and_repeat(&mut proxy, &frame, start);

        let replacement = ActiveConfig::from_content(
            "replacement.toml".to_string(),
            crate::config::default_content().to_string(),
        )
        .unwrap();
        proxy.apply_active_config(replacement).unwrap();

        assert!(proxy.last_frame.is_none());
        assert_eq!(proxy.next_timing_deadline(), None);
        let mut seq = 1;
        proxy
            .handle_timing_tick(&mut seq, start + Duration::from_secs(2))
            .unwrap();
        assert!(receive_uhid_packet(&receiver).is_none());
    }

    #[test]
    fn rejected_config_preserves_live_mapping_runtimes_keyboard_and_repeat() {
        use crate::model::Button;

        let original = ActiveConfig::from_content(
            "original.toml".into(),
            r#"
version = 2
[cross]
remap = "circle"
turbo = true
turbo_interval_ms = 10
[square]
remap = "held"
[macros.held]
mode = "hold"
sequence = [{ key = "key:space", press_ms = 0, release_ms = 50 }]
"#
            .into(),
        )
        .unwrap();
        for (content, code) in [
            ("not valid TOML", "load-failed"),
            ("version = 2\nforce_audio_haptics = 1", "load-failed"),
            // test_proxy uses a read-only hidraw fd, so mode selection fails.
            ("version = 2\nforce_audio_haptics = true", "haptics-failed"),
            (
                "version = 2\noutput_device = \"invalid\"",
                "validation-failed",
            ),
        ] {
            let (mut proxy, receiver) = test_proxy(MappingConfig::default());
            proxy.apply_active_config(original.clone()).unwrap();
            let start = Instant::now();
            let frame = frame_with(&[Button::Cross, Button::Square]);
            prime_runtime_and_repeat(&mut proxy, &frame, start);
            assert_eq!(proxy.keyboard.recorded_key_events(), [(57, true)]);
            let deadline = proxy.next_timing_deadline();

            let invalid =
                ActiveConfig::from_content("invalid.toml".into(), content.into()).unwrap();
            assert_eq!(proxy.apply_active_config(invalid).unwrap_err().0, code);
            assert_eq!(proxy.active_config.as_ref(), Some(&original));
            assert!(!proxy.force_audio_haptics);
            assert_eq!(proxy.output_device_config, "auto");
            assert!(proxy.last_frame.is_some());
            assert!(proxy.last_snapshot.as_ref().unwrap().button(Button::Cross));
            assert!(proxy.last_output.as_ref().unwrap().button(Button::Circle));
            assert_eq!(proxy.next_timing_deadline(), deadline);
            assert!(proxy.runtimes.turbo[0].active);
            assert!(proxy.runtimes.macros[0].active);
            assert_eq!(proxy.keyboard.recorded_key_events(), [(57, true)]);

            // Cached reports and subsequent timer transforms must still use the old config.
            let mut seq = 1;
            proxy.handle_timing_tick(&mut seq, start).unwrap();
            let packet = receive_uhid_packet(&receiver).unwrap();
            assert_eq!(packet[6 + 8] & 0x60, 0x40); // Circle, not Cross.
            proxy
                .handle_timing_tick(&mut seq, start + Duration::from_millis(10))
                .unwrap();
            let packet = receive_uhid_packet(&receiver).unwrap();
            assert_eq!(packet[6 + 8] & 0x60, 0); // Old turbo reaches its off phase.
            proxy
                .handle_timing_tick(&mut seq, start + Duration::from_millis(20))
                .unwrap();
            let packet = receive_uhid_packet(&receiver).unwrap();
            assert_eq!(packet[6 + 8] & 0x60, 0x40); // The next on phase still applies the old remap.
            assert_eq!(proxy.keyboard.recorded_key_events(), [(57, true)]);
        }
    }

    #[test]
    fn target_change_leaves_the_previous_mapping_and_keyboard_intact() {
        for output in ["auto", "dualsense", "dualshock4"] {
            let (mut proxy, _) = test_proxy(MappingConfig::default());
            proxy.keyboard.sync(&HashSet::from([57]));
            let config = ActiveConfig::from_content(
                "/nonexistent/retained.toml".into(),
                format!("version = 2\noutput_device = \"{output}\"\n[cross]\nremap = \"circle\"\n"),
            )
            .unwrap();
            let action = proxy.apply_active_config(config.clone()).unwrap();
            if output == "auto" {
                assert_eq!(action, ConfigApply::Applied);
                assert_eq!(proxy.active_config.as_ref(), Some(&config));
                assert_eq!(
                    proxy.keyboard.recorded_key_events(),
                    [(57, true), (57, false)]
                );
            } else {
                assert_eq!(action, ConfigApply::RebuildTarget);
                assert!(proxy.active_config.is_none());
                assert_eq!(proxy.keyboard.recorded_key_events(), [(57, true)]);
            }
        }
    }

    #[test]
    fn target_rebuilds_keep_physical_node_restricted_until_shutdown() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!("dseuhid-rebuild-{}", std::process::id()));
        let file = std::fs::File::create_new(&path).unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o640))
            .unwrap();
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let original_fd = file.as_raw_fd();
        let mut physical = HidrawDevice::from_test_fd(file.into());
        physical.restrict_test_node(&path);

        for output in ["dualshock4", "dualsense"] {
            let (mut proxy, virtual_peer) = test_proxy(MappingConfig::default());
            proxy.hidraw = physical;
            let config = ActiveConfig::from_content(
                "switch.toml".into(),
                format!("version = 2\noutput_device = \"{output}\"\n"),
            )
            .unwrap();
            assert_eq!(
                proxy.apply_active_config(config).unwrap(),
                ConfigApply::RebuildTarget
            );
            physical = proxy.into_hidraw();
            assert_eq!(receive_uhid_packet(&virtual_peer), Some(vec![])); // EOF
            assert_eq!(physical.as_raw_fd(), original_fd);
            assert_eq!(mode(), 0);
        }
        drop(physical);
        assert_eq!(mode(), 0o640);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn control_apply_rejects_invalid_config_and_defers_target_change_reply() {
        let dir = std::env::temp_dir().join(format!("proxy-apply-{}", std::process::id()));
        let initial = crate::control::ControlState {
            uhid_ready: true,
            needs_config: true,
            bt_haptics: None,
        };
        let mut server = ControlServer::bind(&dir, initial).unwrap();
        let client = crate::control::ControlClient::connect(&dir.join("control.sock")).unwrap();
        assert!(server.drain_requests().unwrap().is_empty());
        assert_eq!(
            client.receive().unwrap(),
            Some(crate::control::ServerPacket::Hello(initial))
        );
        let (mut proxy, _) = test_proxy(MappingConfig::default());
        let old = ActiveConfig::from_content("old.toml".into(), "version = 2\n".into()).unwrap();
        proxy.apply_active_config(old.clone()).unwrap();

        let bad = ActiveConfig::from_content(
            "private-source.toml".into(),
            "version = 2\noutput_device = \"private-invalid-target\"".into(),
        )
        .unwrap();
        client
            .send_request(&ControlRequest::SwitchConfig(bad))
            .unwrap();
        proxy.handle_control_requests(&mut server).unwrap();
        assert_eq!(
            client.receive().unwrap(),
            Some(crate::control::ServerPacket::Error {
                code: "validation-failed".into(),
                message: "configuration validation failed".into(),
            })
        );
        assert_eq!(client.receive().unwrap(), None); // No ACK or success state after rejection.
        assert_eq!(server.state(), initial);
        assert_eq!(proxy.active_config.as_ref(), Some(&old));

        let next = ActiveConfig::from_content(
            "/nonexistent/profile.toml".into(),
            "version = 2\noutput_device = \"dualshock4\"".into(),
        )
        .unwrap();
        client
            .send_request(&ControlRequest::SwitchConfig(next.clone()))
            .unwrap();
        let pending = proxy.handle_control_requests(&mut server).unwrap().unwrap();
        assert_eq!(
            client.receive().unwrap(),
            Some(crate::control::ServerPacket::State(
                crate::control::ControlState {
                    uhid_ready: false,
                    ..initial
                }
            ))
        );
        assert_eq!(client.receive().unwrap(), None);
        assert_eq!(proxy.active_config.as_ref(), Some(&old));
        assert_eq!(pending.request, ControlRequest::SwitchConfig(next));
        drop(client);
        drop(server);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn target_switch_acknowledges_start_or_reports_fatal_failure() {
        use crate::control::{ControlClient, ControlState, ServerPacket};
        use crate::session::{run_connected, SessionExit};
        use nix::poll::{poll, PollFd, PollFlags};
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        let initial = ControlState {
            uhid_ready: false,
            needs_config: false,
            bt_haptics: None,
        };
        let ready = ControlState {
            uhid_ready: true,
            ..initial
        };
        let dir = std::env::temp_dir().join(format!("target-switch-{}", std::process::id()));
        let next_packet = |client: &ControlClient| {
            let mut fds = [PollFd::new(client.as_fd(), PollFlags::POLLIN)];
            assert_eq!(poll(&mut fds, 2000u16).unwrap(), 1);
            client.receive().unwrap().unwrap()
        };
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Outcome {
            Started,
            CreateFailed,
            StartFailed,
        }
        for outcome in [
            Outcome::Started,
            Outcome::CreateFailed,
            Outcome::StartFailed,
        ] {
            let mut control = ControlServer::bind(&dir, initial).unwrap();
            let client = ControlClient::connect(&dir.join("control.sock")).unwrap();
            assert!(control.drain_requests().unwrap().is_empty());
            assert_eq!(next_packet(&client), ServerPacket::Hello(initial));
            let (physical, physical_peer) = packet_pair();
            let (devices, created) = std::sync::mpsc::channel::<(String, OwnedFd)>();
            let worker = std::thread::spawn(move || {
                let device = |expected: &str| {
                    let (output, fd) = created.recv_timeout(Duration::from_secs(2)).unwrap();
                    assert_eq!(output, expected);
                    fd
                };
                let start = (UhidEventType::Start as u32).to_le_bytes();
                let stop = (UhidEventType::Stop as u32).to_le_bytes();
                let old_device = device("dualsense");
                send_test_packet(&old_device, &start);
                assert_eq!(next_packet(&client), ServerPacket::State(ready));
                let new = ActiveConfig::from_content(
                    "new.toml".into(),
                    "version = 2\noutput_device = \"dualshock4\"\n".into(),
                )
                .unwrap();
                client
                    .send_request(&ControlRequest::SwitchConfig(new))
                    .unwrap();
                assert_eq!(next_packet(&client), ServerPacket::State(initial));
                let target = if outcome == Outcome::CreateFailed {
                    None
                } else {
                    let target = device("dualshock4");
                    assert_eq!(client.receive().unwrap(), None);
                    send_test_packet(
                        &target,
                        if outcome == Outcome::Started {
                            &start
                        } else {
                            &stop
                        },
                    );
                    Some(target)
                };
                if outcome == Outcome::Started {
                    assert_eq!(next_packet(&client), ServerPacket::State(ready));
                    assert_eq!(next_packet(&client), ServerPacket::OkSwitchConfig);
                } else {
                    assert_eq!(
                        next_packet(&client),
                        ServerPacket::Error {
                            code: "rebuild-failed".into(),
                            message: "requested target failed to start".into()
                        }
                    );
                }
                assert_eq!(client.receive().unwrap(), None);
                drop(physical_peer);
                target
            });
            let old = ActiveConfig::from_content(
                "old.toml".into(),
                "version = 2\noutput_device = \"dualsense\"\n".into(),
            )
            .unwrap();
            let mut attempts = Vec::new();
            let reason = run_connected(
                HidrawDevice::from_test_fd(physical),
                Some(old),
                &ShutdownSignal::new().unwrap(),
                &mut control,
                |_, active| {
                    let (mut init, receiver) = test_proxy_init(MappingConfig::default());
                    let output = active.as_ref().unwrap().parse().unwrap().output_device;
                    attempts.push(output.clone());
                    assert!(attempts.len() <= 2, "unexpected target creation attempt");
                    if output == "dualshock4" && outcome == Outcome::CreateFailed {
                        return Err(());
                    }
                    init.codec.target = TargetCodec::from_output_device(&output);
                    init.output_device_config = output.clone();
                    init.active_config = active;
                    devices.send((output, receiver)).unwrap();
                    Ok(init)
                },
            );
            assert_eq!(attempts, ["dualsense", "dualshock4"]);
            assert!(if outcome != Outcome::Started {
                matches!(reason, SessionExit::Fatal)
            } else {
                matches!(reason, SessionExit::DeviceGone { .. })
            });
            drop(worker.join().unwrap());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn source_handler_drops_bad_frames_then_forwards_valid_input_and_detects_eof() {
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        DISCONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let (mut proxy, receiver) = test_proxy(MappingConfig::default());
        let (physical, sender) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        send_test_packet(&sender, &[1, 0]);
        send_test_packet(&sender, &[0xff; 64]);
        let report = proxy
            .codec
            .target
            .encode_input(&frame_with(&[crate::model::Button::Cross]), 0)
            .unwrap();
        send_test_packet(&sender, &report);
        let mut seq = 0;
        proxy.handle_hidraw_input(&mut seq).unwrap();
        let packet = receive_uhid_packet(&receiver).unwrap();
        assert_eq!(&packet[..6], &[12, 0, 0, 0, 64, 0]);
        assert_eq!(packet[6 + 8] & 0x20, 0x20);
        assert!(receive_uhid_packet(&receiver).is_none());
        assert!(!DISCONNECTED.load(std::sync::atomic::Ordering::SeqCst));
        nix::sys::socket::shutdown(sender.as_raw_fd(), nix::sys::socket::Shutdown::Write).unwrap();
        proxy.handle_hidraw_input(&mut seq).unwrap();
        assert!(DISCONNECTED.swap(false, std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn mapping_switch_selects_pcm_once_and_preserves_other_game_output() {
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        for output_device in ["auto", "dualshock4"] {
            let target = TargetCodec::from_output_device(output_device);
            let base_toml = format!("version = 2\noutput_device = \"{output_device}\"\n");
            for physical in [PhysicalCodec::Ds5Usb, PhysicalCodec::Ds5Bt] {
                let (mut proxy, uhid_peer) = test_proxy(MappingConfig::default());
                let (hidraw, physical_peer) = packet_pair();
                proxy.hidraw = HidrawDevice::from_test_fd(hidraw);
                proxy.codec.target = target;
                proxy.output_device_config = output_device.into();
                proxy.codec.physical = physical;
                let forced = ActiveConfig::from_content(
                    "pcm.toml".into(),
                    format!("{base_toml}force_audio_haptics = true"),
                )
                .unwrap();
                proxy.apply_active_config(forced.clone()).unwrap();
                let mode = receive_uhid_packet(&physical_peer).unwrap();
                let offset = if physical == PhysicalCodec::Ds5Bt {
                    3
                } else {
                    1
                };
                assert_eq!(mode[offset], 1);
                assert!(mode[offset + 1..offset + 47].iter().all(|&b| b == 0));
                proxy.apply_active_config(forced).unwrap();
                assert!(receive_uhid_packet(&physical_peer).is_none());

                let game = if target == TargetCodec::Ds4Usb {
                    let mut report = vec![0; 32];
                    report[..2].copy_from_slice(&[5, 3]); // Motors and lightbar.
                    report[4..9].copy_from_slice(&[64, 128, 10, 20, 30]);
                    report
                } else {
                    let mut report = vec![0x55; 48];
                    report[0] = 2;
                    report[1] = 0x0f; // Classic rumble and both adaptive triggers.
                    report[39] = 0x06; // Enhanced rumble and lightbar setup.
                    report
                };
                send_test_packet(&uhid_peer, &output_event(&game));
                proxy.handle_uhid_event().unwrap();
                if physical == PhysicalCodec::Ds5Usb {
                    proxy.flush_one_usb_write().unwrap();
                } else {
                    proxy.flush_bt_controls(Instant::now()).unwrap();
                }
                let filtered = receive_uhid_packet(&physical_peer).unwrap();
                let base =
                    ActiveConfig::from_content("game.toml".into(), base_toml.clone()).unwrap();
                proxy.apply_active_config(base).unwrap();
                assert!(receive_uhid_packet(&physical_peer).is_none());
                send_test_packet(&uhid_peer, &output_event(&game));
                proxy.handle_uhid_event().unwrap();
                if physical == PhysicalCodec::Ds5Usb {
                    proxy.flush_one_usb_write().unwrap();
                } else {
                    proxy.flush_bt_controls(Instant::now()).unwrap();
                }
                let normal = receive_uhid_packet(&physical_peer).unwrap();
                let size = if target == TargetCodec::Ds4Usb {
                    62
                } else {
                    47
                };
                let mut expected = normal[offset..offset + size].to_vec();
                assert_ne!(expected[0] & 2, 0);
                assert_ne!(expected[2..4], [0, 0]);
                expected[0] &= !2;
                expected[2..4].fill(0);
                expected[38] &= !4;
                assert_eq!(filtered[offset..offset + size], expected);
            }
        }
    }

    #[test]
    fn failed_startup_haptics_keeps_input_running_and_allows_config_reapply() {
        use crate::control::{ControlClient, ControlState, ServerPacket};
        use nix::poll::{poll, PollFd, PollFlags};

        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("proxy-haptics-start-{}", std::process::id()));
        let initial = ControlState {
            uhid_ready: false,
            needs_config: false,
            bt_haptics: None,
        };
        let mut server = ControlServer::bind(&dir, initial).unwrap();
        let client = ControlClient::connect(&dir.join("control.sock")).unwrap();
        assert!(server.drain_requests().unwrap().is_empty());
        assert_eq!(
            client.receive().unwrap(),
            Some(ServerPacket::Hello(initial))
        );

        let config = ActiveConfig::from_content(
            "pcm.toml".into(),
            "version = 2\nforce_audio_haptics = true\n[cross]\nremap = \"circle\"".into(),
        )
        .unwrap();
        let (mut proxy, uhid_peer) =
            test_proxy(config.parse().unwrap().to_mapping_config().unwrap());
        proxy.active_config = Some(config.clone());
        proxy.force_audio_haptics = true;
        let (physical, peer) = packet_pair();
        // A full nonblocking output queue fails the initial mode write with EAGAIN.
        while send(physical.as_raw_fd(), &[0; 48], MsgFlags::MSG_NOSIGNAL).is_ok() {}
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        let worker = std::thread::spawn(move || {
            let mut input = [0; 64];
            input[0] = 1;
            input[8] = 0x28; // Cross pressed, neutral D-pad.
            send_test_packet(&peer, &input);
            let mut fds = [PollFd::new(uhid_peer.as_fd(), PollFlags::POLLIN)];
            assert_eq!(poll(&mut fds, 3000u16).unwrap(), 1);
            let mapped = receive_uhid_packet(&uhid_peer).unwrap();
            assert_eq!(mapped[6 + 8] & 0x60, 0x40); // Circle, as configured.
            assert_eq!(
                client.receive().unwrap(),
                Some(ServerPacket::State(ControlState {
                    uhid_ready: true,
                    needs_config: true,
                    bt_haptics: None,
                }))
            );

            while receive_uhid_packet(&peer).is_some() {}
            client
                .send_request(&ControlRequest::SwitchConfig(config))
                .unwrap();
            let mut fds = [PollFd::new(peer.as_fd(), PollFlags::POLLIN)];
            assert_eq!(poll(&mut fds, 3000u16).unwrap(), 1);
            assert_eq!(receive_uhid_packet(&peer).unwrap()[..2], [2, 1]);
            uhid_peer // Keep UHID open while the physical peer disconnects.
        });
        assert!(matches!(
            proxy.run(&ShutdownSignal::new().unwrap(), &mut server, &mut None),
            ExitReason::DeviceGone
        ));
        worker.join().unwrap();
        assert!(proxy.force_audio_haptics);
        assert!(!server.state().needs_config);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn audio_device_follows_bluetooth_controller_identity() {
        use crate::control::HapticsDevice;
        let (mut proxy, _peer) = test_proxy(MappingConfig::default());
        for (source, target, expected) in [
            (
                SonyDeviceKind::DualSense,
                TargetCodec::Ds5UsbAuto,
                Some(HapticsDevice::DualSense),
            ),
            (
                SonyDeviceKind::DualSenseEdge,
                TargetCodec::Ds5UsbAuto,
                Some(HapticsDevice::DualSenseEdge),
            ),
            (
                SonyDeviceKind::DualSenseEdge,
                TargetCodec::Ds5UsbForced,
                Some(HapticsDevice::DualSense),
            ),
            (
                SonyDeviceKind::DualSense,
                TargetCodec::Ds5UsbForced,
                Some(HapticsDevice::DualSense),
            ),
            (
                SonyDeviceKind::DualSenseEdge,
                TargetCodec::Ds4Usb,
                Some(HapticsDevice::DualSenseEdge),
            ),
            (
                SonyDeviceKind::DualSense,
                TargetCodec::Ds4Usb,
                Some(HapticsDevice::DualSense),
            ),
        ] {
            proxy.source_kind = source;
            proxy.codec.target = target;
            proxy.codec.physical = PhysicalCodec::Ds5Bt;
            assert_eq!(proxy.haptics_device(), expected);
            proxy.codec.physical = PhysicalCodec::Ds5Usb;
            assert_eq!(proxy.haptics_device(), None);
        }
    }

    #[test]
    fn bluetooth_pcm_endpoint_is_available_with_every_target() {
        use crate::control::{ControlClient, ControlState, HapticsDevice, ServerPacket};

        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("proxy-audio-target-{}", std::process::id()));
        for (output, next_output, expected) in [
            ("auto", "dualshock4", Some(HapticsDevice::DualSenseEdge)),
            (
                "dualshock4",
                "dualsense",
                Some(HapticsDevice::DualSenseEdge),
            ),
            ("dualsense", "dualshock4", Some(HapticsDevice::DualSense)),
        ] {
            let initial = ControlState {
                uhid_ready: false,
                needs_config: false,
                bt_haptics: None,
            };
            let mut server = ControlServer::bind(&dir, initial).unwrap();
            let client = ControlClient::connect(&dir.join("control.sock")).unwrap();
            assert!(server.drain_requests().unwrap().is_empty());
            assert_eq!(
                client.receive().unwrap(),
                Some(ServerPacket::Hello(initial))
            );
            let (mut proxy, uhid_peer) = test_proxy(MappingConfig::default());
            let (physical, physical_peer) = packet_pair();
            proxy.hidraw = HidrawDevice::from_test_fd(physical);
            proxy.codec.source = SourceCodec::Ds5Bt;
            proxy.codec.physical = PhysicalCodec::Ds5Bt;
            proxy.codec.target = TargetCodec::from_output_device(output);
            proxy.source_kind = SonyDeviceKind::DualSenseEdge;
            proxy.output_device_config = output.into();
            proxy.force_audio_haptics = true;
            let pcm_path = dir.join(crate::control::haptics::HAPTICS_SOCKET);
            let worker_path = pcm_path.clone();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                // Keep the simulated devices connected until the config exits the loop.
                // If this worker fails, dropping the peers also wakes the proxy.
                let _uhid_peer = uhid_peer;
                let deadline = Instant::now() + Duration::from_secs(3);
                let state = loop {
                    if let Some(ServerPacket::State(state)) = client.receive().unwrap() {
                        break state;
                    }
                    assert!(Instant::now() < deadline, "missing session state");
                    std::thread::sleep(Duration::from_millis(1));
                };
                assert!(state.uhid_ready);
                let mode = receive_uhid_packet(&physical_peer).unwrap();
                assert_eq!(&mode[..4], &[0x31, 0, 0x10, 1]);
                assert_eq!(state.bt_haptics, expected);
                assert_eq!(worker_path.exists(), expected.is_some());
                let config = ActiveConfig::from_content(
                    "audio-target.toml".into(),
                    format!("version = 2\noutput_device = \"{next_output}\"\n"),
                )
                .unwrap();
                client
                    .send_request(&ControlRequest::SwitchConfig(config))
                    .unwrap();
                done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            });
            let shutdown = ShutdownSignal::new().unwrap();
            let reason = proxy.run(&shutdown, &mut server, &mut None);
            let _ = done_tx.send(());
            worker.join().unwrap();
            assert!(matches!(reason, ExitReason::ConfigChanged(_)));
            assert!(!pcm_path.exists(), "old PCM endpoint survived session exit");

            // The worker unplugged the physical peer between the two epoll loops.
            let physical = proxy.into_hidraw();
            let (mut next_proxy, _virtual_peer) = test_proxy(MappingConfig::default());
            next_proxy.hidraw = physical;
            assert!(matches!(
                next_proxy.run(&shutdown, &mut server, &mut None),
                ExitReason::DeviceGone
            ));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn speaker_demo_shares_pcm_timer_and_mutes_on_underrun_or_teardown() {
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        DISCONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let (mut proxy, _uhid_peer) = test_proxy(MappingConfig::default());
        let (physical, peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        proxy.codec.physical = PhysicalCodec::Ds5Bt;
        let mut sequence = 0;
        for teardown in [false, true] {
            proxy.live_haptics.push(
                crate::control::haptics::AudioFrame {
                    haptics: [12; 64],
                    speaker: Some([0x5a; 200]),
                },
                Instant::now(),
            );
            let deadline = proxy.next_timing_deadline().unwrap();
            proxy.handle_timing_tick(&mut 0, deadline).unwrap();
            for (id, length) in [(0x31, 78), (0x36, 398)] {
                let report = receive_uhid_packet(&peer).unwrap();
                assert_eq!(report.len(), length);
                assert_eq!(&report[..2], &[id, sequence << 4]);
                sequence += 1;
                if id == 0x31 {
                    assert_eq!(&report[3..5], &[0xa1, 0x82]);
                    assert_eq!(report[8], 100);
                    assert_eq!(report[10], 0x09);
                    assert_eq!(report[12], 0x10);
                    assert_eq!(report[40], 0x0a);
                    // No trigger, LED, microphone volume or rumble values are set.
                    for (index, value) in report[3..74].iter().enumerate() {
                        if ![3, 4, 8, 10, 12, 40].contains(&(index + 3)) {
                            assert_eq!(*value, 0);
                        }
                    }
                }
            }
            assert!(receive_uhid_packet(&peer).is_none());
            assert!(proxy.speaker_active);
            if teardown {
                proxy.clear_timing_state();
            } else {
                proxy
                    .handle_timing_tick(&mut 0, proxy.next_timing_deadline().unwrap())
                    .unwrap();
            }
            let mute = receive_uhid_packet(&peer).unwrap();
            assert_eq!(&mute[..4], &[0x31, sequence << 4, 0x10, 0x20]);
            sequence += 1;
            assert!(mute[4..74].iter().all(|&b| b == 0));
            let silence = receive_uhid_packet(&peer).unwrap();
            assert_eq!(&silence[..2], &[0x32, sequence << 4]);
            sequence += 1;
            assert!(silence[13..77].iter().all(|&b| b == 0));
            assert!(!proxy.speaker_active);
            assert!(proxy.next_timing_deadline().is_none());
            assert!(receive_uhid_packet(&peer).is_none());
        }
    }

    #[test]
    fn live_pcm_uses_timer_without_mode_output_and_stops_on_teardown() {
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        DISCONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let (mut proxy, _uhid_peer) = test_proxy(MappingConfig::default());
        let (physical, peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        proxy.codec.physical = PhysicalCodec::Ds5Bt;
        let now = Instant::now();
        let samples = std::array::from_fn(|i| i as i8 - 32);
        proxy.live_haptics.push(
            crate::control::haptics::AudioFrame {
                haptics: samples,
                speaker: None,
            },
            now,
        );
        assert!(receive_uhid_packet(&peer).is_none());
        let deadline = proxy.next_timing_deadline().unwrap();
        proxy.handle_timing_tick(&mut 0, deadline).unwrap();
        let report = receive_uhid_packet(&peer).unwrap();
        assert_eq!(report.len(), 142);
        assert_eq!(report[0], 0x32);
        assert_eq!(&report[13..77], samples.map(|s| s as u8));
        assert!(receive_uhid_packet(&peer).is_none());
        proxy.clear_timing_state();
        let stop = receive_uhid_packet(&peer).unwrap();
        assert_eq!(stop[0], 0x32);
        assert!(stop[13..77].iter().all(|b| *b == 0));
        assert!(proxy.next_timing_deadline().is_none());
    }

    #[test]
    fn live_haptics_write_failure_preserves_input_path() {
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        DISCONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let (mut proxy, uhid_peer) = test_proxy(MappingConfig::default());
        let (physical, peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        proxy.codec.physical = PhysicalCodec::Ds5Bt;
        let start = Instant::now();
        proxy.live_haptics.push(
            crate::control::haptics::AudioFrame {
                haptics: [12; 64],
                speaker: None,
            },
            start,
        );
        let deadline = proxy.next_timing_deadline().unwrap();
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let physical =
            std::mem::replace(&mut proxy.hidraw, HidrawDevice::from_test_fd(full.into()));
        proxy.handle_timing_tick(&mut 0, deadline).unwrap();
        assert!(proxy.live_haptics.next_deadline().is_none());
        assert!(!DISCONNECTED.load(std::sync::atomic::Ordering::SeqCst));
        proxy.hidraw = physical;
        let input = proxy
            .codec
            .target
            .encode_input(&frame_with(&[]), 0)
            .unwrap();
        send_test_packet(&peer, &input);
        proxy.handle_hidraw_input(&mut 0).unwrap();
        assert_one_input_packet_then_empty(&uhid_peer);
    }

    #[test]
    fn bt_output_skips_only_identical_static_controls() {
        let (mut proxy, receiver) = test_proxy(MappingConfig::default());
        let (physical, peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        proxy.codec.physical = PhysicalCodec::Ds5Bt;

        let mut light = [0; 64];
        light[..3].copy_from_slice(&[2, 0, 4]);
        light[45..48].fill(255);
        light[60..].copy_from_slice(&[0x4c, 0x47, 0xd6, 0xeb]);
        let mut off = [0; 48];
        off[0] = 2;
        off[1] = 0x0c;
        off[11] = 5;
        off[22] = 5;
        let mut empty = [0; 48];
        empty[0] = 2;
        let mut changed = light;
        changed[60] ^= 1;
        let mut active = off;
        active[11] = 0x26;

        for data in [
            &light[..],
            &off,
            &empty,
            &light,
            &off,
            &changed,
            &active,
            &active,
            &off,
        ] {
            send_test_packet(&receiver, &output_event(data));
            proxy.handle_uhid_event().unwrap();
            proxy.flush_bt_controls(Instant::now()).unwrap();
        }
        for (seq, data) in [&light[..], &off, &empty].iter().enumerate() {
            let packet = receive_uhid_packet(&peer).unwrap();
            assert_eq!(packet[1], (seq as u8) << 4);
            assert_eq!(&packet[3..data.len() + 2], &data[1..]);
        }
        assert!(receive_uhid_packet(&peer).is_none());
        // Only the newest trigger state survives the burst. The light update
        // still carries its changed trailing bytes when the timer sends it.
        for (seq, data) in [(3, &changed[..]), (4, &off[..])] {
            let deadline = proxy.next_timing_deadline().unwrap();
            proxy.handle_timing_tick(&mut 0, deadline).unwrap();
            let packet = receive_uhid_packet(&peer).unwrap();
            assert_eq!(packet[1], seq << 4);
            assert_eq!(&packet[3..data.len() + 2], &data[1..]);
        }
        assert!(proxy.next_timing_deadline().is_none());
        assert!(receive_uhid_packet(&peer).is_none());
    }

    #[test]
    fn bt_light_flood_obeys_burst_and_rate_and_flushes_the_final_color() {
        let (mut proxy, _uhid) = test_proxy(MappingConfig::default());
        let (physical, peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        proxy.codec.physical = PhysicalCodec::Ds5Bt;
        let start = Instant::now();
        let mut light = [0u8; 48];
        light[..3].copy_from_slice(&[2, 0, 4]);
        let mut writes = 0;
        for i in 0..400u16 {
            let now = start + Duration::from_micros(2500 * u64::from(i));
            light[45..47].copy_from_slice(&i.to_le_bytes());
            proxy.submit_bt_turn(&light, now).unwrap();
            if let Some(report) = receive_uhid_packet(&peer) {
                writes += 1;
                assert_eq!(&report[47..49], &i.to_le_bytes());
            }
            if i < 3 {
                assert_eq!(writes, i + 1);
            }
            assert!(receive_uhid_packet(&peer).is_none());
            assert!(u64::from(writes) <= 3 + u64::from(i) * 30 / 400);
        }
        assert_eq!(writes, 32);
        let due = proxy.next_timing_deadline().unwrap();
        proxy
            .handle_timing_tick(&mut 0, due - Duration::from_nanos(1))
            .unwrap();
        assert!(receive_uhid_packet(&peer).is_none());
        proxy.handle_timing_tick(&mut 0, due).unwrap();
        assert_eq!(
            &receive_uhid_packet(&peer).unwrap()[47..49],
            &399u16.to_le_bytes()
        );
        assert!(proxy.next_timing_deadline().is_none());

        for i in 0..20 {
            let now = start + Duration::from_secs(2) + Duration::from_millis(50 * i);
            light[45] = i as u8;
            proxy.submit_bt_turn(&light, now).unwrap();
            assert_eq!(receive_uhid_packet(&peer).unwrap()[47], i as u8);
            assert!(proxy.next_timing_deadline().is_none());
        }
    }

    #[test]
    fn bt_repeats_preserve_credit_and_pending_updates_keep_the_last_requested_state() {
        let (mut proxy, _uhid) = test_proxy(MappingConfig::default());
        let (physical, peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        proxy.codec.physical = PhysicalCodec::Ds5Bt;
        let now = Instant::now();
        let mut light = [0u8; 48];
        light[..3].copy_from_slice(&[2, 0, 4]);
        let mut rumble = [0u8; 48];
        rumble[..5].copy_from_slice(&[2, 3, 0, 64, 32]);
        let mut trigger = [0u8; 48];
        trigger[..2].copy_from_slice(&[2, 4]);
        trigger[11] = 0x26;
        // Repeats do not consume either of the remaining two burst tokens.
        for data in [&light, &light, &light, &rumble, &trigger] {
            proxy.submit_bt_turn(data, now).unwrap();
        }
        for data in [&light, &rumble, &trigger] {
            assert_eq!(&receive_uhid_packet(&peer).unwrap()[3..50], &data[1..]);
        }

        // Later requests cover the first pending color entirely.
        light[45] = 20;
        proxy.submit_bt_turn(&light, now).unwrap();
        light[45] = 0;
        proxy.submit_bt_turn(&light, now).unwrap();
        let mut mixed = rumble;
        mixed[2] = 4;
        mixed[45] = 30;
        proxy.submit_bt_turn(&mixed, now).unwrap();
        trigger[11] = 5;
        proxy.submit_bt_turn(&trigger, now).unwrap();
        // The mixed report is still the only writer of rumble; the last color wins.
        light[45] = 80;
        proxy.submit_bt_turn(&light, now).unwrap();
        for data in [&mixed, &trigger, &light] {
            let due = proxy.next_timing_deadline().unwrap();
            proxy.handle_timing_tick(&mut 0, due).unwrap();
            assert_eq!(&receive_uhid_packet(&peer).unwrap()[3..50], &data[1..]);
        }
        assert!(proxy.next_timing_deadline().is_none());
    }

    #[test]
    fn pending_color_reversal_and_pcm_mode_switch_reach_the_controller() {
        let (mut proxy, _uhid) = test_proxy(MappingConfig::default());
        let (physical, peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        proxy.codec.physical = PhysicalCodec::Ds5Bt;
        let now = Instant::now();
        let mut light = [0u8; 48];
        light[..3].copy_from_slice(&[2, 0, 4]);
        for color in [1, 2, 3, 4, 3] {
            light[45] = color;
            proxy.submit_bt_turn(&light, now).unwrap();
        }
        for color in [1, 2, 3] {
            assert_eq!(receive_uhid_packet(&peer).unwrap()[47], color);
        }
        assert!(receive_uhid_packet(&peer).is_none());
        let mut rumble = [0; 48];
        rumble[..5].copy_from_slice(&[2, 3, 0, 88, 77]);
        proxy.submit_bt_turn(&rumble, now).unwrap();
        // Internal mode setup bypasses the exhausted game budget.
        proxy.select_audio_haptics().unwrap();
        assert_eq!(&receive_uhid_packet(&peer).unwrap()[3..7], &[1, 0, 0, 0]);
        let due = proxy.next_timing_deadline().unwrap();
        proxy.handle_timing_tick(&mut 0, due).unwrap();
        assert_eq!(receive_uhid_packet(&peer).unwrap()[47], 3);
        let due = proxy.next_timing_deadline().unwrap();
        proxy.handle_timing_tick(&mut 0, due).unwrap();
        assert_eq!(&receive_uhid_packet(&peer).unwrap()[3..7], &[1, 0, 0, 0]);
        assert!(proxy.next_timing_deadline().is_none());
    }

    #[test]
    fn forced_pcm_keeps_mixed_ds5_and_converted_ds4_reports_out_of_repeat_filter() {
        let (mut proxy, _receiver) = test_proxy(MappingConfig::default());
        let (physical, peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        proxy.codec.physical = PhysicalCodec::Ds5Bt;
        proxy.force_audio_haptics = true;

        // After PCM filtering, both requests encode as a lightbar-only update.
        let mut mixed = [0; 48];
        mixed[..5].copy_from_slice(&[2, 2, 4, 80, 100]);
        mixed[39] = 4;
        mixed[45..48].copy_from_slice(&[3, 5, 7]);
        let mut ds4 = [0; 32];
        ds4[..2].copy_from_slice(&[5, 2]);
        ds4[6..9].copy_from_slice(&[3, 5, 7]);
        for (target, data) in [
            (TargetCodec::Ds5UsbAuto, mixed.as_slice()),
            (TargetCodec::Ds4Usb, ds4.as_slice()),
        ] {
            proxy.codec.target = target;
            proxy.controls = output::ControlQueue::default();
            for _ in 0..2 {
                proxy.submit_bt_turn(data, Instant::now()).unwrap();
                let report = receive_uhid_packet(&peer).unwrap();
                assert_eq!(&report[3..7], &[0, 4, 0, 0]);
                assert_eq!(report[41], 0);
                assert_eq!(&report[47..50], &[3, 5, 7]);
            }
        }
    }

    // Three active-trigger writes exhaust the burst at a fixed instant.
    pub(super) fn busy_bt_proxy() -> (Proxy, OwnedFd, OwnedFd, Instant) {
        let (mut proxy, uhid) = test_proxy(MappingConfig::default());
        let (physical, peer) = packet_pair();
        proxy.codec.physical = PhysicalCodec::Ds5Bt;
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        let now = Instant::now();
        let mut active = [0; 48];
        active[..2].copy_from_slice(&[2, 0x0c]);
        active[11] = 0x26;
        active[22] = 0x26;
        for _ in 0..3 {
            proxy.submit_bt_turn(&active, now).unwrap();
            assert_eq!(&receive_uhid_packet(&peer).unwrap()[3..50], &active[1..]);
        }
        (proxy, uhid, peer, now)
    }

    #[test]
    fn queued_light_keeps_its_position_only_across_independent_controls() {
        let mut light = [0; 48];
        light[..3].copy_from_slice(&[2, 0, 4]);
        let mut new_light = light;
        new_light[45] = 70;
        // Trigger, player LED, unflagged. Only the trigger may be crossed.
        for (flags, light_first) in [([4, 0], true), ([0, 0x10], false), ([0, 0], false)] {
            let (mut proxy, _uhid, peer, now) = busy_bt_proxy();
            let mut other = [0; 48];
            other[0] = 2;
            other[1..3].copy_from_slice(&flags);
            for data in [&light, &other, &new_light] {
                proxy.submit_bt_turn(data, now).unwrap();
            }
            let expected = if light_first {
                [&new_light, &other]
            } else {
                [&other, &new_light]
            };
            for data in expected {
                let due = proxy.next_timing_deadline().unwrap();
                proxy.handle_timing_tick(&mut 0, due).unwrap();
                assert_eq!(&receive_uhid_packet(&peer).unwrap()[3..50], &data[1..]);
            }
            assert!(proxy.next_timing_deadline().is_none());
            assert!(receive_uhid_packet(&peer).is_none());
        }
    }

    #[test]
    fn ds4_light_updates_use_the_bt_burst_and_coalesce_to_the_last_color() {
        let (mut proxy, _uhid) = test_proxy(MappingConfig::default());
        let (physical, peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        proxy.codec.physical = PhysicalCodec::Ds5Bt;
        proxy.codec.target = TargetCodec::Ds4Usb;
        let now = Instant::now();
        let mut light = [0; 32];
        light[..2].copy_from_slice(&[5, 2]);
        for red in 1..=5 {
            light[6] = red;
            proxy.submit_bt_turn(&light, now).unwrap();
        }
        for red in 1..=3 {
            let packet = receive_uhid_packet(&peer).unwrap();
            assert_eq!((packet[4], packet[47]), (4, red));
        }
        assert!(receive_uhid_packet(&peer).is_none());
        let due = proxy.next_timing_deadline().unwrap();
        proxy.handle_timing_tick(&mut 0, due).unwrap();
        assert_eq!(receive_uhid_packet(&peer).unwrap()[47], 5);
        assert!(proxy.next_timing_deadline().is_none());
        assert!(receive_uhid_packet(&peer).is_none());
    }

    #[test]
    fn edge_indicator_update_survives_a_later_common_control() {
        let (mut proxy, _uhid, peer, now) = busy_bt_proxy();
        proxy.source_kind = SonyDeviceKind::DualSenseEdge;
        let mut indicator = [0; 64];
        indicator[0] = 2;
        indicator[39] = 0x80;
        indicator[41] = 0x80;
        indicator[48] = 3; // Update profile indicators, allow profile switching.
        indicator[49] = 1;
        let mut next = indicator;
        next[48] = 2; // Keep switching enabled, leave the indicators alone.
        next[49] = 0;
        for report in [&indicator, &next] {
            proxy.submit_bt_turn(report, now).unwrap();
        }
        for report in [&indicator, &next] {
            let due = proxy.next_timing_deadline().unwrap();
            proxy.handle_timing_tick(&mut 0, due).unwrap();
            assert_eq!(&receive_uhid_packet(&peer).unwrap()[3..66], &report[1..]);
        }
        assert!(proxy.next_timing_deadline().is_none());
    }

    #[test]
    fn rebuilding_as_ds4_releases_triggers_even_with_a_pending_stop() {
        use crate::control::{ControlClient, ControlState};
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        let (mut proxy, _uhid, peer, now) = busy_bt_proxy();
        let mut off = [0; 48];
        off[..2].copy_from_slice(&[2, 0x0c]);
        off[11] = 5;
        off[22] = 5;
        proxy.submit_bt_turn(&off, now).unwrap();
        assert!(receive_uhid_packet(&peer).is_none());

        let dir = std::env::temp_dir().join(format!("proxy-trigger-switch-{}", std::process::id()));
        let mut server = ControlServer::bind(
            &dir,
            ControlState {
                uhid_ready: false,
                needs_config: false,
                bt_haptics: None,
            },
        )
        .unwrap();
        let client = ControlClient::connect(&dir.join("control.sock")).unwrap();
        assert!(server.drain_requests().unwrap().is_empty());
        let config = ActiveConfig::from_content(
            "switch.toml".into(),
            "version = 2\noutput_device = \"dualshock4\"\n".into(),
        )
        .unwrap();
        client
            .send_request(&ControlRequest::SwitchConfig(config))
            .unwrap();
        let reason = proxy.run(&ShutdownSignal::new().unwrap(), &mut server, &mut None);
        assert!(matches!(reason, ExitReason::ConfigChanged(_)));
        assert_eq!(&receive_uhid_packet(&peer).unwrap()[3..50], &off[1..]);
        assert!(receive_uhid_packet(&peer).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn speaker_mute_supersedes_only_older_game_volume() {
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        DISCONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let (mut proxy, _uhid, peer, now) = busy_bt_proxy();
        proxy.speaker_active = true;
        let mut mixed = [0; 48];
        mixed[..3].copy_from_slice(&[2, 0x20, 4]);
        mixed[6] = 75;
        mixed[45] = 35;
        let mut volume = mixed;
        volume[2] = 0;
        proxy.submit_bt_turn(&mixed, now).unwrap();
        proxy.submit_bt_turn(&volume, now).unwrap();
        proxy.live_haptics.push(
            crate::control::haptics::AudioFrame {
                haptics: [12; 64],
                speaker: None,
            },
            now,
        );
        let due = proxy.next_timing_deadline().unwrap();
        proxy.handle_timing_tick(&mut 0, due).unwrap();
        let mute = receive_uhid_packet(&peer).unwrap();
        assert_eq!((mute[3], mute[8]), (0x20, 0));
        assert_eq!(receive_uhid_packet(&peer).unwrap()[0], 0x32);
        let after = now + Duration::from_secs(1);
        proxy.handle_timing_tick(&mut 0, after).unwrap();
        assert_eq!(receive_uhid_packet(&peer).unwrap()[0], 0x32); // PCM underrun.
        let light = receive_uhid_packet(&peer).unwrap();
        assert_eq!((light[3], light[4], light[47]), (0, 4, 35));
        assert!(receive_uhid_packet(&peer).is_none());
        assert!(proxy.next_timing_deadline().is_none());
        proxy.submit_bt_turn(&volume, after).unwrap();
        let later = receive_uhid_packet(&peer).unwrap();
        assert_eq!((later[3], later[8]), (0x20, 75));
    }

    #[test]
    fn output_handler_drops_invalid_reports_and_keeps_running_after_write_failure() {
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        DISCONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let (mut proxy, receiver) = test_proxy(MappingConfig::default());
        let (physical, physical_peer) = packet_pair();
        proxy.hidraw = HidrawDevice::from_test_fd(physical);
        proxy.codec.physical = PhysicalCodec::Ds5Bt;
        let mut valid = vec![0; 48];
        valid[0] = 2;
        valid[2] = 4;
        valid[45] = 67;
        send_test_packet(&receiver, &output_event(&[2])); // Too short for BT output.
        send_test_packet(&receiver, &output_event(&valid));
        proxy.handle_uhid_event().unwrap();
        proxy.flush_bt_controls(Instant::now()).unwrap();
        let output = receive_uhid_packet(&physical_peer).unwrap();
        assert_eq!(&output[..3], &[0x31, 0, 0x10]);
        assert_eq!(&output[3..50], &valid[1..]);
        assert!(receive_uhid_packet(&physical_peer).is_none());

        // ENOSPC is an output failure, not a device-disconnect error.
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let original =
            std::mem::replace(&mut proxy.hidraw, HidrawDevice::from_test_fd(full.into()));
        valid[45] = 68;
        send_test_packet(&receiver, &output_event(&valid));
        proxy.handle_uhid_event().unwrap();
        assert!(proxy.flush_bt_controls(Instant::now()).is_err());
        assert!(!DISCONNECTED.load(std::sync::atomic::Ordering::SeqCst));
        proxy.hidraw = original;
        send_test_packet(&receiver, &output_event(&valid));
        proxy.handle_uhid_event().unwrap();
        proxy.flush_bt_controls(Instant::now()).unwrap();
        let output = receive_uhid_packet(&physical_peer).unwrap();
        assert_eq!(&output[3..50], &valid[1..]);
        let input = proxy
            .codec
            .target
            .encode_input(&frame_with(&[]), 0)
            .unwrap();
        send_test_packet(&physical_peer, &input);
        proxy.handle_hidraw_input(&mut 0).unwrap();
        assert_one_input_packet_then_empty(&receiver);
    }

    #[test]
    fn feature_handler_replies_with_cache_fallback_missing_and_forwarding_error() {
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        DISCONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let (mut proxy, receiver) = test_proxy(MappingConfig::default());
        let fallback = proxy
            .codec
            .target
            .fallback_feature_report(0x09, None)
            .unwrap();
        proxy.report_cache.insert(0x09, vec![9, 42, 43]);
        for (id, rtype, report, expected, error) in [
            (1u32, 0, 0x09, vec![9, 42, 43], 0u16),
            (2, 0, 0xff, vec![], 1),
            (6, 0, 0x21, vec![0x21, 0, 0, 0, 0], 0),
            (7, 1, 0x09, vec![], 1), // Output GET must skip the cache.
            (8, 2, 0x21, vec![], 1), // Input GET must skip target fallbacks.
        ] {
            let mut event = vec![9, 0, 0, 0];
            event.extend_from_slice(&id.to_le_bytes());
            event.extend_from_slice(&[report, rtype]);
            send_test_packet(&receiver, &event);
            proxy.handle_uhid_event().unwrap();
            let reply = receive_uhid_packet(&receiver).unwrap();
            assert_eq!(&reply[..4], &[10, 0, 0, 0]);
            assert_eq!(&reply[4..8], &id.to_le_bytes());
            assert_eq!(&reply[8..10], &error.to_le_bytes());
            assert_eq!(&reply[10..12], &(expected.len() as u16).to_le_bytes());
            assert_eq!(&reply[12..], expected);
        }
        proxy.report_cache = FeatureReportCache::default();
        send_test_packet(&receiver, &[9, 0, 0, 0, 3, 0, 0, 0, 9, 0]);
        proxy.handle_uhid_event().unwrap();
        let reply = receive_uhid_packet(&receiver).unwrap();
        assert_eq!(&reply[4..10], &[3, 0, 0, 0, 0, 0]);
        assert_eq!(&reply[12..], fallback);

        // /dev/null cannot serve HIDIOCSFEATURE; the error must be acknowledged.
        send_test_packet(&receiver, &[13, 0, 0, 0, 4, 0, 0, 0, 8, 0, 1, 0, 8]);
        proxy.handle_uhid_event().unwrap();
        assert!(proxy.flush_one_usb_write().is_err());
        assert_eq!(
            receive_uhid_packet(&receiver).unwrap(),
            [14, 0, 0, 0, 4, 0, 0, 0, 1, 0]
        );
        assert!(!DISCONNECTED.load(std::sync::atomic::Ordering::SeqCst));
        // A subsequent request is still served after the failed feature operation.
        send_test_packet(&receiver, &[9, 0, 0, 0, 5, 0, 0, 0, 9, 0]);
        proxy.handle_uhid_event().unwrap();
        assert_eq!(&receive_uhid_packet(&receiver).unwrap()[12..], fallback);
    }

    #[test]
    fn malformed_uhid_event_and_kernel_stop_are_fatal_handler_errors() {
        let _guard = EVENT_TEST_LOCK.lock().unwrap();
        let (mut proxy, receiver) = test_proxy(MappingConfig::default());
        send_test_packet(&receiver, &[6, 0, 0, 0]);
        assert_eq!(
            proxy.handle_uhid_event().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        send_test_packet(&receiver, &[3, 0, 0, 0]);
        assert_eq!(
            proxy.handle_uhid_event().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn disconnect_or_shutdown_cleanup_discards_old_timing_emissions() {
        let start = Instant::now();
        let (mut proxy, receiver) = test_proxy(turbo_mapping());
        let frame = frame_with(&[crate::model::Button::Cross]);
        prime_runtime_and_repeat(&mut proxy, &frame, start);

        // run() calls this common cleanup for every exit reason, including
        // physical disconnect and user shutdown.
        proxy.clear_timing_state();

        assert!(proxy.last_frame.is_none());
        assert_eq!(proxy.next_timing_deadline(), None);
        let mut seq = 1;
        proxy
            .handle_timing_tick(&mut seq, start + Duration::from_secs(2))
            .unwrap();
        assert!(receive_uhid_packet(&receiver).is_none());
    }

    #[test]
    fn repeat_mode_validation_accepts_only_named_modes() {
        assert!(matches!(
            parse_repeat_mode("passthrough"),
            Ok(RepeatMode::Passthrough)
        ));
        assert!(matches!(
            parse_repeat_mode("seq_only"),
            Ok(RepeatMode::SeqOnly)
        ));
        assert!(matches!(
            parse_repeat_mode("seq_ts"),
            Ok(RepeatMode::SeqAndTimestamp)
        ));
        let error = match parse_repeat_mode("invalid") {
            Err(error) => error,
            Ok(_) => panic!("invalid repeat mode was accepted"),
        };
        assert_eq!(
            error,
            "invalid DSEUHID_BT_DS5_USB_REPEAT_MODE=invalid; expected passthrough|seq_only|seq_ts"
        );
    }

    #[test]
    fn repeat_rate_validation_enforces_inclusive_bounds() {
        assert_eq!(parse_repeat_hz("TEST_REPEAT_HZ", "1"), Ok(1));
        assert_eq!(parse_repeat_hz("TEST_REPEAT_HZ", "2000"), Ok(2000));
        for value in ["0", "2001", "invalid"] {
            assert_eq!(
                parse_repeat_hz("TEST_REPEAT_HZ", value).unwrap_err(),
                format!("invalid TEST_REPEAT_HZ={value}; expected integer 1..=2000")
            );
        }
    }

    #[test]
    fn ds5_repeat_advances_sequence_without_timestamp_in_seq_only_mode() {
        let mut report = [0u8; 64];
        report[28..32].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        let mut seq = 0x41;

        advance_repeat_report(
            &mut report,
            &mut seq,
            10,
            RepeatMode::SeqOnly,
            RepeatTarget::Ds5Usb,
        );

        assert_eq!(seq, 0x42);
        assert_eq!(report[7], 0x42);
        assert_eq!(&report[28..32], &0x1234_5678u32.to_le_bytes());
    }

    #[test]
    fn ds4_repeat_advances_ds4_sequence_fields() {
        let mut report = [0u8; 64];
        report[7] = 0x03;
        report[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
        report[34] = 0x12;
        let mut seq = 0x3F;

        advance_repeat_report(
            &mut report,
            &mut seq,
            10,
            RepeatMode::SeqOnly,
            RepeatTarget::Ds4Usb,
        );

        assert_eq!(seq, 0);
        assert_eq!(report[7], 0x03);
        assert_eq!(&report[10..12], &0u16.to_le_bytes());
        assert_eq!(report[34], 0);
    }

    #[test]
    fn public_control_errors_do_not_expose_config_details() {
        assert_eq!(
            public_control_error_message("load-failed"),
            "configuration load failed"
        );
        assert_eq!(
            public_control_error_message("validation-failed"),
            "configuration validation failed"
        );
        assert_eq!(
            public_control_error_message("mapping-failed"),
            "configuration mapping failed"
        );
    }
}
