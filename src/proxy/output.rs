use std::io;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use log::{debug, error, info};

use crate::codec::{
    Ds5ControlKind, Ds5UsbOutput, HapticsFrame, OutputCommand, PhysicalCodec, TargetCodec,
};

use super::{is_disconnect_io_error, Proxy, DISCONNECTED};

struct SentControl {
    sent_at: Instant,
    report: Vec<u8>,
}

impl SentControl {
    fn is_repeat(&self, output: &[u8], now: Instant) -> bool {
        // Refresh on the next request after 100 ms in case another writer intervened.
        self.report == output && now.duration_since(self.sent_at) < Duration::from_millis(100)
    }
}

#[derive(Default)]
struct SentControls {
    lightbar: Option<SentControl>,
    triggers_off: Option<SentControl>,
}

impl SentControls {
    fn slot(&mut self, kind: Ds5ControlKind) -> Option<(&mut Option<SentControl>, SendOutcome)> {
        match kind {
            Ds5ControlKind::Lightbar => Some((&mut self.lightbar, SendOutcome::SkippedLightbar)),
            Ds5ControlKind::BothTriggersOff => {
                Some((&mut self.triggers_off, SendOutcome::SkippedTriggersOff))
            }
            Ds5ControlKind::Empty => None,
            Ds5ControlKind::Other => {
                *self = Self::default();
                None
            }
        }
    }
}

#[derive(Clone, Copy)]
enum SendOutcome {
    SkippedLightbar,
    SkippedTriggersOff,
}

const TOKEN_PERIOD: Duration = Duration::from_nanos(1_000_000_000_u64.div_ceil(30));
const BURST: u32 = 3;
const USB_QUEUE_LIMIT: usize = 32;

struct PendingControl {
    output: Ds5UsbOutput,
    fields: u64,
    ordering_mask: u64,
    kind: Ds5ControlKind,
    force_audio: bool,
}

pub(super) struct ControlQueue {
    sent: SentControls,
    pending: Vec<PendingControl>,
    // Finish the current dispatch batch while newer arrivals coalesce in the tail.
    // Otherwise a flood of overlapping light/rumble updates can starve one field.
    batch_left: usize,
    // A physical SET_REPORT must follow preceding USB writes and be acknowledged.
    usb_feature: Option<(u32, Vec<u8>)>,
    // Time at which all three tokens will have been replenished.
    full_at: Instant,
}

impl Default for ControlQueue {
    fn default() -> Self {
        Self {
            sent: SentControls::default(),
            pending: Vec::new(),
            usb_feature: None,
            batch_left: 0,
            full_at: Instant::now(),
        }
    }
}

impl ControlQueue {
    fn next_token(&self) -> Instant {
        self.full_at - TOKEN_PERIOD * (BURST - 1)
    }

    pub(super) fn bt_deadline(&self, physical: PhysicalCodec) -> Option<Instant> {
        (physical == PhysicalCodec::Ds5Bt && !self.pending.is_empty()).then(|| self.next_token())
    }

    fn take_due(&mut self, now: Instant) -> Option<PendingControl> {
        if self.pending.is_empty() || now < self.next_token() {
            return None;
        }
        self.full_at = self.full_at.max(now) + TOKEN_PERIOD;
        self.take_next()
    }

    fn take_next(&mut self) -> Option<PendingControl> {
        if self.batch_left == 0 {
            self.batch_left = self.pending.len();
        }
        self.batch_left = self.batch_left.checked_sub(1)?;
        Some(self.pending.remove(0))
    }

    pub(super) fn usb_can_read(&self) -> bool {
        self.pending.len() < USB_QUEUE_LIMIT && self.usb_feature.is_none()
    }

    pub(super) fn has_usb_work(&self, physical: PhysicalCodec) -> bool {
        physical == PhysicalCodec::Ds5Usb
            && (!self.pending.is_empty() || self.usb_feature.is_some())
    }

    pub(super) fn queue_usb_feature(&mut self, id: u32, data: Vec<u8>) {
        self.usb_feature = Some((id, data));
    }

    fn enqueue(&mut self, control: PendingControl) -> usize {
        // Zero marks an ordered USB report. Never merge updates across it.
        if control.fields == 0 {
            self.pending.push(control);
            return 0;
        }
        // Independent controls keep their place even if both are updated on every game frame.
        if let Some(last) = self
            .pending
            .iter_mut()
            .rfind(|p| p.ordering_mask & control.ordering_mask != 0)
        {
            if last.fields == control.fields {
                *last = control;
                return 1;
            }
        }
        // Keep mixed reports in order. Within this coalescible tail, each
        // survivor supplies a field not yet covered by a newer update.
        let before = self.pending.len();
        let mut newer = control.fields;
        for i in (self.batch_left..before).rev() {
            let fields = self.pending[i].fields;
            if fields == 0 {
                break;
            }
            if fields & !newer == 0 {
                self.pending.remove(i);
            }
            newer |= fields;
        }
        let replaced = before - self.pending.len();
        self.pending.push(control);
        replaced
    }
}

#[derive(Default)]
pub(super) struct ControlOutputStats {
    started: Option<Instant>,
    received: u64,
    written: u64,
    coalesced: u64,
    skipped_lightbar: u64,
    skipped_triggers_off: u64,
    failed: u64,
}

impl ControlOutputStats {
    fn log_if_due(&mut self, now: Instant, physical: PhysicalCodec) {
        let elapsed = now.duration_since(*self.started.get_or_insert(now));
        if elapsed >= Duration::from_secs(5) {
            let transport = if physical == PhysicalCodec::Ds5Usb {
                "USB"
            } else {
                "BT"
            };
            debug!(
                "{transport} control output: elapsed_ms={}, received={}, written={}, coalesced={}, skipped_lightbar={}, skipped_triggers_off={}, failed={}",
                elapsed.as_millis(), self.received, self.written, self.coalesced, self.skipped_lightbar, self.skipped_triggers_off, self.failed
            );
            *self = Self {
                started: Some(now),
                ..Self::default()
            };
        }
    }
}

fn output_codec_error(error: crate::codec::CodecError) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("output codec error: {error:?}"),
    )
}

impl Proxy {
    pub(super) fn submit_control(&mut self, data: &[u8], now: Instant) -> io::Result<()> {
        let usb = self.codec.physical == PhysicalCodec::Ds5Usb;
        self.output_stats.log_if_due(now, self.codec.physical);
        self.output_stats.received += 1;
        let output = self.codec.target.decode_control(data);
        let (flags, mut kind) = match output.control_fields() {
            Ok(fields) => fields,
            Err(_) if usb => (0, Ds5ControlKind::Other),
            Err(error) => {
                self.output_stats.failed += 1;
                return Err(output_codec_error(error));
            }
        };
        let ordering_mask = Ds5UsbOutput::ordering_mask(flags);
        let fields = if usb && ordering_mask == u64::MAX {
            // Opaque or order-sensitive USB reports keep their original bytes and position.
            0
        } else if flags == 0 {
            1 << 32 // Bluetooth uses a separate slot for unflagged state.
        } else {
            flags
        };
        if self.codec.target == TargetCodec::Ds4Usb {
            kind = Ds5ControlKind::Other;
        }
        if !usb {
            if let Some((Some(last), skipped)) = self.controls.sent.slot(kind) {
                if last.is_repeat(output.as_bytes(), now)
                    && !self.controls.pending.iter().any(|p| p.fields & fields != 0)
                {
                    match skipped {
                        SendOutcome::SkippedLightbar => self.output_stats.skipped_lightbar += 1,
                        SendOutcome::SkippedTriggersOff => {
                            self.output_stats.skipped_triggers_off += 1
                        }
                    }
                    return Ok(());
                }
            }
        }
        self.output_stats.coalesced += self.controls.enqueue(PendingControl {
            output,
            fields,
            ordering_mask,
            kind,
            force_audio: self.force_audio_haptics,
        }) as u64;
        Ok(())
    }

    pub(super) fn flush_bt_controls(&mut self, now: Instant) -> io::Result<()> {
        self.output_stats.log_if_due(now, self.codec.physical);
        while let Some(control) = self.controls.take_due(now) {
            // Save the original, before masking rumble. A failed write clears the history.
            if let Some((slot, _)) = self.controls.sent.slot(control.kind) {
                *slot = Some(SentControl {
                    sent_at: now,
                    report: control.output.as_bytes().to_vec(),
                });
            }
            self.write_control(control)?;
        }
        Ok(())
    }

    pub(super) fn flush_one_usb_write(&mut self) -> io::Result<()> {
        if let Some(control) = self.controls.take_next() {
            return self.write_control(control);
        }
        if let Some((id, data)) = self.controls.usb_feature.take() {
            let result = self.hidraw.send_feature_report(&data);
            if let Err(e) = self
                .uhid
                .send_set_report_reply(id, u16::from(result.is_err()))
            {
                log::warn!("failed to send SET_REPORT reply: {e}");
            }
            result?;
        }
        Ok(())
    }

    fn write_control(&mut self, control: PendingControl) -> io::Result<()> {
        if let Err(error) =
            self.send_output_command(&control.output.into_command(control.force_audio))
        {
            self.output_stats.failed += 1;
            return Err(error);
        }
        self.output_stats.written += 1;
        Ok(())
    }

    fn send_output_command(&mut self, command: &OutputCommand) -> io::Result<()> {
        let report = self
            .codec
            .physical
            .encode_output(command, &mut self.physical_output_state)
            .map_err(output_codec_error)?;
        if let Err(error) = self.hidraw.write_output(&report) {
            self.controls.sent = SentControls::default();
            if is_disconnect_io_error(&error) {
                DISCONNECTED.store(true, Ordering::SeqCst);
            }
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn select_audio_haptics(&mut self) -> io::Result<()> {
        self.send_output_command(&OutputCommand::Ds5Usb(Ds5UsbOutput::audio_haptics_mode()))?;
        for control in &mut self.controls.pending {
            control.force_audio = true;
        }
        self.controls.sent = SentControls::default();
        Ok(())
    }

    pub(super) fn reset_triggers_for_rebuild(&mut self) -> io::Result<()> {
        if self.codec.target != TargetCodec::Ds4Usb {
            self.send_output_command(&OutputCommand::Ds5Usb(Ds5UsbOutput::triggers_off()))?;
        }
        Ok(())
    }

    fn discard_pending_speaker_volume(&mut self) {
        let volume = u64::from(Ds5UsbOutput::SPEAKER_VOLUME);
        let mut in_batch = self.controls.batch_left;
        self.controls.pending.retain_mut(|control| {
            let reserved = in_batch > 0;
            in_batch = in_batch.saturating_sub(1);
            if control.fields & volume == 0 {
                return true;
            }
            control.fields &= !volume;
            if control.fields == 0 {
                if reserved {
                    self.controls.batch_left -= 1;
                }
                self.output_stats.coalesced += 1;
                return false;
            }
            control.output.clear_speaker_volume_update();
            control.ordering_mask = Ds5UsbOutput::ordering_mask(control.fields);
            true
        });
    }

    fn set_speaker_mode(&mut self, active: bool) -> io::Result<()> {
        self.send_output_command(&OutputCommand::Ds5Usb(Ds5UsbOutput::speaker_demo_mode(
            active,
        )))?;
        self.discard_pending_speaker_volume();
        self.controls.sent = SentControls::default();
        Ok(())
    }

    fn send_live_audio(&mut self, frame: crate::control::haptics::AudioFrame) -> io::Result<()> {
        let speaker_active = frame.speaker.is_some();
        if speaker_active != self.speaker_active {
            self.set_speaker_mode(speaker_active)?;
            self.speaker_active = speaker_active;
            info!(
                "Bluetooth speaker demo {}",
                if speaker_active { "started" } else { "stopped" }
            );
        }
        if let Some(speaker) = frame.speaker {
            self.send_output_command(&OutputCommand::Audio {
                haptics: HapticsFrame(frame.haptics),
                speaker,
            })?;
            // Combined Opus frames also write the speaker volume.
            self.discard_pending_speaker_volume();
        } else {
            self.send_output_command(&OutputCommand::Haptics(HapticsFrame(frame.haptics)))?;
        }
        Ok(())
    }

    fn stop_speaker(&mut self) {
        if self.speaker_active {
            self.speaker_active = false;
            if !DISCONNECTED.load(Ordering::SeqCst) {
                if let Err(error) = self.set_speaker_mode(false) {
                    error!("failed to mute speaker: {error}");
                }
            }
        }
    }

    pub(super) fn handle_haptics_tick(&mut self, now: Instant) {
        if let Some(frame) = self.live_haptics.take_due_frame(now) {
            if let Err(error) = self.send_live_audio(frame) {
                self.stop_speaker();
                self.live_haptics = super::LiveHaptics::default();
                error!("live haptics stopped after output failure: {error}");
            }
        }
    }

    pub(super) fn stop_live_haptics(&mut self) {
        self.stop_speaker();
        let active = self.live_haptics.next_deadline().is_some();
        self.live_haptics = super::LiveHaptics::default();
        if active && !DISCONNECTED.load(Ordering::SeqCst) {
            if let Err(error) =
                self.send_output_command(&OutputCommand::Haptics(HapticsFrame::SILENCE))
            {
                error!("failed to send haptics silence: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_and_invalid_reports_start_new_statistics_windows() {
        let (mut proxy, _uhid, _peer, start) = crate::proxy::tests::busy_bt_proxy();
        let mut light = [0; 48];
        light[..3].copy_from_slice(&[2, 0, 4]);
        proxy
            .submit_bt_turn(&light, start + Duration::from_millis(4999))
            .unwrap();
        assert_eq!(proxy.output_stats.written, 4);

        let boundary = start + Duration::from_secs(5);
        proxy.submit_bt_turn(&light, boundary).unwrap();
        let stats = &proxy.output_stats;
        assert_eq!(stats.started, Some(boundary));
        assert_eq!(
            (stats.received, stats.skipped_lightbar, stats.written),
            (1, 1, 0)
        );

        let after_idle = boundary + Duration::from_secs(10);
        proxy.submit_bt_turn(&[], after_idle).unwrap_err();
        let stats = &proxy.output_stats;
        assert_eq!(stats.started, Some(after_idle));
        assert_eq!(
            (stats.received, stats.failed, stats.skipped_lightbar),
            (1, 1, 0)
        );
    }

    #[test]
    fn repeated_report_refreshes_at_100_ms() {
        let now = Instant::now();
        let report = Ds5UsbOutput::speaker_demo_mode(false);
        let last = SentControl {
            sent_at: now,
            report: report.as_bytes().to_vec(),
        };
        assert!(last.is_repeat(report.as_bytes(), now + Duration::from_millis(99)));
        assert!(!last.is_repeat(report.as_bytes(), now + Duration::from_millis(100)));
    }
}
