use std::os::fd::AsRawFd;
use std::sync::{Arc, RwLock};

use dseuhid::{config, control, mapping, shutdown::ShutdownSignal};
use log::{debug, error, info, warn};

use crate::codec::{CodecPipeline, FeatureReportCache};
use crate::daemon::reject_inactive_control;
use crate::device::{self, DeviceInfo, HidrawDevice};
use crate::keyboard::KeyboardDevice;
use crate::proxy::{self, Proxy, ProxyInit};
use crate::uhid::UhidDevice;

pub(crate) enum SessionExit {
    DeviceGone { reset_config: bool },
    Shutdown,
    Fatal,
}

fn is_controller_gone_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::EIO | libc::ENODEV | libc::ENXIO)
    )
}

pub(crate) fn run(
    dev_info: &DeviceInfo,
    active_config: &Option<config::ActiveConfig>,
    shutdown: &ShutdownSignal,
    control: &mut control::ControlServer,
) -> SessionExit {
    let mut hidraw = match HidrawDevice::open(&dev_info.path) {
        Ok(device) => device,
        Err((operation, e)) if is_controller_gone_error(&e) => {
            warn!("controller disconnected during initialization: path={}, operation={operation}, error={e}", dev_info.path.display());
            return SessionExit::DeviceGone {
                reset_config: false,
            };
        }
        Err((operation, e)) => {
            error!(
                "controller initialization failed: path={}, operation={operation}, error={e}",
                dev_info.path.display()
            );
            return SessionExit::Fatal;
        }
    };

    if let Err(e) = hidraw.restrict_evdev_nodes() {
        warn!("failed to restrict input nodes: {e}");
    }

    run_connected(
        hidraw,
        active_config.clone(),
        shutdown,
        control,
        |hidraw, active| prepare_proxy(dev_info, hidraw, active),
    )
}

// CREATE2 queues asynchronous registration. Watch the source and shutdown signal
// while waiting for START so a disappearing controller cannot complete a switch.
fn wait_for_target_start(
    uhid: &UhidDevice,
    hidraw: &HidrawDevice,
    shutdown: &ShutdownSignal,
) -> std::io::Result<StartOutcome> {
    use nix::poll::{poll, PollFd, PollFlags};
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "waiting for UHID_START",
            ));
        }
        let mut fds = [
            PollFd::new(uhid.as_fd(), PollFlags::POLLIN),
            PollFd::new(hidraw.as_fd(), PollFlags::empty()),
            PollFd::new(shutdown.as_fd(), PollFlags::POLLIN),
        ];
        match poll(&mut fds, remaining.as_millis().max(1) as u16) {
            Err(nix::errno::Errno::EINTR) | Ok(0) => continue,
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        if !fds[1].revents().unwrap_or(PollFlags::empty()).is_empty() {
            return Ok(StartOutcome::DeviceGone);
        }
        if fds[2]
            .revents()
            .unwrap_or(PollFlags::empty())
            .contains(PollFlags::POLLIN)
            && shutdown.consume()?
        {
            return Ok(StartOutcome::Shutdown);
        }
        if !fds[0]
            .revents()
            .unwrap_or(PollFlags::empty())
            .contains(PollFlags::POLLIN)
        {
            return Err(std::io::Error::other("poll failed before UHID_START"));
        }
        match uhid.recv_event()? {
            Some(crate::uhid::UhidEvent::Start) => return Ok(StartOutcome::Started),
            Some(event) => {
                return Err(std::io::Error::other(format!(
                    "expected UHID_START, received {event:?}"
                )))
            }
            None => continue,
        }
    }
}

enum StartOutcome {
    Started,
    DeviceGone,
    Shutdown,
}

pub(crate) fn run_connected(
    mut hidraw: HidrawDevice,
    mut config: Option<config::ActiveConfig>,
    shutdown: &ShutdownSignal,
    control: &mut control::ControlServer,
    mut prepare: impl FnMut(&HidrawDevice, Option<config::ActiveConfig>) -> Result<ProxyInit, ()>,
) -> SessionExit {
    let mut switch = None;
    loop {
        let prepared = prepare(&hidraw, config)
            .map_err(|()| proxy::ExitReason::FatalError)
            .and_then(
                |init| match wait_for_target_start(&init.uhid, &hidraw, shutdown) {
                    Ok(StartOutcome::Started) => {
                        info!(
                            "virtual HID device started: controller={}, output={}",
                            init.source_kind.name(),
                            init.output_device_config
                        );
                        Ok(init)
                    }
                    Ok(StartOutcome::DeviceGone) => Err(proxy::ExitReason::DeviceGone),
                    Ok(StartOutcome::Shutdown) => Err(proxy::ExitReason::UserShutdown),
                    Err(e) => {
                        error!("virtual HID device failed to start: {e}");
                        Err(proxy::ExitReason::FatalError)
                    }
                },
            );
        let reason = match prepared {
            Ok(init) => {
                // During a switch, leave later requests queued behind its reply.
                if switch.is_none() {
                    if let Err(e) = reject_inactive_control(control) {
                        error!("failed to handle control requests before startup: {e}");
                        return SessionExit::Fatal;
                    }
                }
                let mut proxy = Proxy::new(hidraw, init);
                let reason = proxy.run(shutdown, control, &mut switch);
                hidraw = proxy.into_hidraw();
                reason
            }
            Err(reason) => reason,
        };
        match reason {
            proxy::ExitReason::ConfigChanged(pending) => {
                let control::ControlRequest::SwitchConfig(active) = &pending.request;
                config = Some(active.clone());
                switch = Some(pending);
            }
            proxy::ExitReason::FatalError => {
                if let Some(pending) = switch {
                    control.reply_error(
                        pending.client.as_raw_fd(),
                        "rebuild-failed",
                        "requested target failed to start",
                    );
                }
                return SessionExit::Fatal;
            }
            proxy::ExitReason::DeviceGone | proxy::ExitReason::UserShutdown => {
                if let Some(pending) = switch {
                    control.reply_error(
                        pending.client.as_raw_fd(),
                        "not-ready",
                        "controller session ended",
                    );
                }
                if matches!(reason, proxy::ExitReason::DeviceGone) {
                    hidraw.clear_restored_paths();
                    return SessionExit::DeviceGone { reset_config: true };
                }
                return SessionExit::Shutdown;
            }
        }
    }
}

fn prepare_proxy(
    dev_info: &DeviceInfo,
    hidraw: &HidrawDevice,
    active_config: Option<config::ActiveConfig>,
) -> Result<ProxyInit, ()> {
    let loaded_config = match active_config.as_ref() {
        Some(active) => {
            info!("loading config: source={}", active.source());
            match active.parse() {
                Ok(cfg) => Some(cfg),
                Err(e) => {
                    error!("failed to parse active config: {e}");
                    return Err(());
                }
            }
        }
        None => None,
    };
    let output_device = loaded_config
        .as_ref()
        .map_or_else(|| "auto".to_string(), |cfg| cfg.output_device.clone());
    let codec_pipeline =
        CodecPipeline::from_device_and_output(dev_info.kind, dev_info.transport, &output_device);
    let mapping = match loaded_config.as_ref() {
        Some(cfg) => match cfg.to_mapping_config() {
            Ok(mapping) => {
                for name in config::ALL_BUTTON_NAMES {
                    if !cfg.buttons.contains_key(*name) {
                        debug!("button not configured; using passthrough: button={name}");
                    }
                }
                proxy::warn_ignored_edge_passthroughs(cfg, dev_info.kind, codec_pipeline.target);
                mapping
            }
            Err(e) => {
                error!("failed to build mapping: {e}");
                return Err(());
            }
        },
        None => {
            info!("no config specified; using passthrough mode");
            mapping::MappingConfig::default()
        }
    };
    let mapping = Arc::new(RwLock::new(mapping));

    let mut uhid = match UhidDevice::open() {
        Ok(device) => device,
        Err(e) => {
            error!("failed to open /dev/uhid: {e}");
            error!("UHID kernel module may be unavailable; verify with: modprobe uhid");
            return Err(());
        }
    };

    let target_identity = codec_pipeline
        .target
        .usb_identity(dev_info, hidraw.report_descriptor());
    let mut report_cache = FeatureReportCache::from_descriptor(target_identity.report_descriptor)
        .ok_or_else(|| error!("invalid target HID report descriptor"))?;
    for request in codec_pipeline
        .physical
        .feature_reports_to_cache(codec_pipeline.target)
    {
        let mut buf = vec![request.report_id];
        buf.resize(request.size, 0);
        if device::ioctl_get_feature_report(hidraw.as_raw_fd(), &mut buf).is_ok() {
            match codec_pipeline.physical.decode_feature_report(*request, buf) {
                Ok(data) => {
                    debug!(
                        "feature report cached: report_id=0x{:02x}",
                        request.report_id
                    );
                    report_cache.insert(request.report_id, data);
                }
                Err(_) => {
                    warn!(
                        "invalid feature report; using target response: report_id=0x{:02x}",
                        request.report_id
                    );
                }
            }
        } else {
            warn!(
                "failed to read feature report; using target response: report_id=0x{:02x}",
                request.report_id
            );
        }
    }
    codec_pipeline
        .target
        .seed_feature_reports(&mut report_cache);

    if let Err(e) = uhid.create(
        &target_identity.name,
        "",
        target_identity.uniq,
        0x0003,
        dev_info.vid as u32,
        target_identity.product_id,
        0x0100,
        0,
        target_identity.report_descriptor,
    ) {
        error!("failed to create virtual HID device: {e}");
        return Err(());
    }

    debug!(
        "virtual HID device creation submitted: name={}, output={}",
        target_identity.name, target_identity.label
    );

    info!("proxy initializing");
    let keyboard = match KeyboardDevice::open() {
        Ok(keyboard) => {
            info!("virtual keyboard created");
            keyboard
        }
        Err(e) => {
            warn!("virtual keyboard unavailable; keyboard targets disabled: {e}");
            KeyboardDevice::dummy()
        }
    };

    Ok(ProxyInit {
        uhid,
        keyboard,
        mapping,
        active_config,
        report_cache,
        codec: codec_pipeline,
        source_kind: dev_info.kind,
        output_device_config: output_device,
        force_audio_haptics: loaded_config
            .as_ref()
            .is_some_and(|cfg| cfg.force_audio_haptics),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_disconnect_takes_precedence_over_target_start() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        let (source, peer) = UnixStream::pair().unwrap();
        let (target, mut kernel) = UnixStream::pair().unwrap();
        kernel
            .write_all(&(crate::uhid::UhidEventType::Start as u32).to_le_bytes())
            .unwrap();
        drop(peer);
        let result = wait_for_target_start(
            &UhidDevice::from_test_fd(target.into()),
            &HidrawDevice::from_test_fd(source.into()),
            &ShutdownSignal::new().unwrap(),
        )
        .unwrap();
        assert!(matches!(result, StartOutcome::DeviceGone));
    }

    #[test]
    fn controller_probe_preserves_ioctl_errno_for_session_classification() {
        let (operation, err) = HidrawDevice::open(std::path::Path::new("/dev/null"))
            .err()
            .expect("regular character device does not implement HIDIOCGRAWINFO");
        assert_eq!(operation, "HIDIOCGRAWINFO");
        assert_eq!(err.raw_os_error(), Some(libc::ENOTTY));
        assert!(!is_controller_gone_error(&err));
    }

    #[test]
    fn controller_open_retries_only_device_gone_errors() {
        for errno in [libc::ENOENT, libc::EIO, libc::ENODEV, libc::ENXIO] {
            assert!(is_controller_gone_error(
                &std::io::Error::from_raw_os_error(errno)
            ));
        }
        for errno in [libc::EACCES, libc::EINVAL, libc::EBADF] {
            assert!(!is_controller_gone_error(
                &std::io::Error::from_raw_os_error(errno)
            ));
        }
    }
}
