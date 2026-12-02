use std::io;
use std::time::Instant;

use log::{debug, info, trace, warn};

use crate::codec::PhysicalCodec;
use crate::uhid::UhidEvent;

use super::{hex_prefix, report_id_label, CachedReportSource, Proxy};

impl Proxy {
    pub(super) fn handle_uhid_event(&mut self) -> io::Result<()> {
        // The fd is level-triggered. Leave room for audio and timer deadlines during output floods.
        for _ in 0..32 {
            if self.codec.physical == PhysicalCodec::Ds5Usb && !self.controls.usb_can_read() {
                break;
            }
            match self.uhid.recv_event() {
                Ok(Some(event)) => match event {
                    UhidEvent::Start => {
                        info!("virtual HID device started");
                    }
                    UhidEvent::Stop => {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "virtual HID device stopped by kernel",
                        ));
                    }
                    UhidEvent::Open => {
                        debug!("virtual HID device opened by client");
                    }
                    UhidEvent::Close => {
                        debug!("virtual HID device closed by client");
                    }
                    UhidEvent::Output { rtype, ref data } => {
                        if rtype == 1 {
                            trace!(
                                "UHID OUTPUT received: size={}, report_id={}",
                                data.len(),
                                report_id_label(data)
                            );
                            if let Err(error) = self.submit_control(data, Instant::now()) {
                                warn!(
                                    "failed to queue output report: target={:?}, controller={:?}, size={}, report_id={}, error={error}",
                                    self.codec.target, self.codec.physical, data.len(), report_id_label(data)
                                );
                            }
                        } else {
                            warn!(
                                "UHID OUTPUT ignored: unexpected rtype={rtype}, size={}, report_id={}",
                                data.len(),
                                report_id_label(data)
                            );
                        }
                    }
                    UhidEvent::GetReport { id, rnum, rtype } => {
                        trace!("UHID GET_REPORT received: id={id}, rnum={rnum}, rtype={rtype}");
                        match self.get_cached_report(rtype, rnum) {
                            Some(report) => {
                                match report.source {
                                    CachedReportSource::PhysicalCache => {
                                        trace!("GET_REPORT served from cache: rnum={rnum}");
                                    }
                                    CachedReportSource::TargetFallback => {
                                        trace!(
                                            "GET_REPORT served from target response: rnum={rnum}"
                                        );
                                    }
                                }
                                if let Err(e) = self.uhid.send_get_report_reply(id, 0, &report.data)
                                {
                                    warn!("failed to send GET_REPORT reply: {e}");
                                }
                            }
                            None => {
                                warn!("GET_REPORT unavailable; returning error: rtype={rtype}, rnum={rnum}");
                                if let Err(e) = self.uhid.send_get_report_reply(id, 1, &[]) {
                                    warn!("failed to send GET_REPORT reply: {e}");
                                }
                            }
                        }
                    }
                    UhidEvent::Unknown(event_type) => {
                        warn!("unknown UHID event type: type={event_type}");
                    }
                    UhidEvent::SetReport {
                        id,
                        rnum,
                        rtype,
                        ref data,
                    } => {
                        trace!(
                            "UHID SET_REPORT received: id={id}, rnum={rnum}, rtype={rtype}, size={}, report_id={}",
                            data.len(),
                            report_id_label(data)
                        );
                        if rtype == crate::uhid::UHID_FEATURE_REPORT {
                            if let Some(full_data) =
                                self.codec
                                    .physical
                                    .encode_set_report(self.codec.target, rnum, data)
                            {
                                self.controls.queue_usb_feature(id, full_data);
                                break;
                            } else if self.codec.physical == PhysicalCodec::Ds5Bt
                                && self.physical_set_report_unsupported_warned.insert(rnum)
                            {
                                debug!(
                                    "Bluetooth SET_REPORT dropped: unsupported, rnum=0x{rnum:02x}, size={}, report_id={}",
                                    data.len(),
                                    report_id_label(data)
                                );
                                debug!(
                                    "Bluetooth SET_REPORT data: prefix_32={}",
                                    hex_prefix(data, 32)
                                );
                            }
                        }
                        if let Err(e) = self.uhid.send_set_report_reply(id, 0) {
                            warn!("failed to send SET_REPORT reply: {e}");
                        }
                    }
                },
                Ok(None) => break,
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
