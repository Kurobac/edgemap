use std::collections::HashSet;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;

use log::{info, warn};

use crate::keycodes::{is_modifier_key, ALL_KEYCODES};

// uinput ioctls
const UI_SET_EVBIT: u32 = 0x40045564;
const UI_SET_KEYBIT: u32 = 0x40045565;
const UI_DEV_DESTROY: u64 = (0x55u64 << 8) | 0x02;

#[repr(C)]
struct InputEvent {
    time_sec: libc::time_t,
    time_usec: libc::suseconds_t,
    ev_type: u16,
    code: u16,
    value: i32,
}

impl Drop for KeyboardDevice {
    fn drop(&mut self) {
        self.sync(&HashSet::new());
        if let Some(fd) = &self.fd {
            let ret = unsafe { libc::ioctl(fd.as_raw_fd(), UI_DEV_DESTROY) };
            if ret < 0 {
                warn!(
                    "failed to destroy virtual keyboard: {}",
                    io::Error::last_os_error()
                );
            } else {
                info!("uinput UI_DEV_DESTROY sent");
            }
        }
    }
}

pub struct KeyboardDevice {
    fd: Option<OwnedFd>,
    held_keys: HashSet<u16>,
    syn_pending: bool,
    #[cfg(test)]
    recorded_key_events: Vec<(u16, bool)>,
}

impl KeyboardDevice {
    pub fn open() -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")?;

        let fd = OwnedFd::from(file);
        let raw = fd.as_raw_fd();

        set_bit(raw, UI_SET_EVBIT, 0x01).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("failed to enable uinput EV_KEY capability: {e}"),
            )
        })?;
        set_bit(raw, UI_SET_EVBIT, 0x00).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("failed to enable uinput EV_SYN capability: {e}"),
            )
        })?;

        for code in ALL_KEYCODES {
            set_bit(raw, UI_SET_KEYBIT, *code).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("failed to enable uinput key capability: code={code}, error={e}"),
                )
            })?;
        }

        unsafe {
            Self::create_device(raw)?;
        }

        Ok(Self {
            fd: Some(fd),
            held_keys: HashSet::new(),
            syn_pending: false,
            #[cfg(test)]
            recorded_key_events: Vec::new(),
        })
    }

    pub fn dummy() -> Self {
        Self {
            fd: None,
            held_keys: HashSet::new(),
            syn_pending: false,
            #[cfg(test)]
            recorded_key_events: Vec::new(),
        }
    }

    pub(crate) fn sync(&mut self, desired: &HashSet<u16>) {
        let mut releases: Vec<_> = self.held_keys.difference(desired).copied().collect();
        releases.sort_unstable_by_key(|&code| (is_modifier_key(code), code));
        let mut presses: Vec<_> = desired.difference(&self.held_keys).copied().collect();
        presses.sort_unstable_by_key(|&code| (!is_modifier_key(code), code));

        let changes = releases
            .into_iter()
            .map(|code| (code, false))
            .chain(presses.into_iter().map(|code| (code, true)));
        for (code, pressed) in changes {
            if let Err(e) = self.send_event(0x01, code, i32::from(pressed)) {
                log::error!("failed to write uinput key event: {e}");
                break;
            }
            if pressed {
                self.held_keys.insert(code);
            } else {
                self.held_keys.remove(&code);
            }
            self.syn_pending = true;
            #[cfg(test)]
            self.recorded_key_events.push((code, pressed));
        }

        // A failed SYN still needs a retry even if all desired keys are now held.
        if self.syn_pending {
            match self.send_event(0x00, 0, 0) {
                Ok(()) => self.syn_pending = false,
                Err(e) => log::error!("failed to write uinput SYN event: {e}"),
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn recorded_key_events(&self) -> &[(u16, bool)] {
        &self.recorded_key_events
    }

    fn send_event(&self, ev_type: u16, code: u16, value: i32) -> io::Result<()> {
        if let Some(fd) = &self.fd {
            let event = InputEvent {
                time_sec: 0,
                time_usec: 0,
                ev_type,
                code,
                value,
            };
            write_input_event(fd.as_raw_fd(), &event)?;
        }
        Ok(())
    }

    unsafe fn create_device(fd: libc::c_int) -> io::Result<()> {
        #[repr(C)]
        struct UinputUserDev {
            name: [u8; 80],
            id: InputId,
            ff_effects_max: u32,
            absmax: [i32; 64],
            absmin: [i32; 64],
            absfuzz: [i32; 64],
            absflat: [i32; 64],
        }
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct InputId {
            bustype: u16,
            vendor: u16,
            product: u16,
            version: u16,
        }

        let name = b"edgemap Keyboard\0";
        let mut name_buf = [0u8; 80];
        name_buf[..name.len()].copy_from_slice(name);

        let dev = UinputUserDev {
            name: name_buf,
            id: InputId {
                bustype: 0x0003,
                vendor: 0x054C,
                product: 0x0DF2,
                version: 0x0100,
            },
            ff_effects_max: 0,
            absmax: [0i32; 64],
            absmin: [0i32; 64],
            absfuzz: [0i32; 64],
            absflat: [0i32; 64],
        };

        let ret = libc::write(
            fd,
            &dev as *const UinputUserDev as *const libc::c_void,
            std::mem::size_of::<UinputUserDev>(),
        );
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }

        let request = ((0x55u64) << 8) | (0x01u64);
        let ret = libc::ioctl(fd, request);
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(())
    }
}

fn write_input_event(fd: libc::c_int, event: &InputEvent) -> io::Result<()> {
    let size = std::mem::size_of::<InputEvent>();
    let ret = unsafe { libc::write(fd, event as *const InputEvent as *const libc::c_void, size) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else if ret as usize != size {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short uinput event write",
        ))
    } else {
        Ok(())
    }
}

fn set_bit(fd: libc::c_int, cmd: u32, bit: u16) -> io::Result<()> {
    let cmd_nr = match cmd {
        UI_SET_EVBIT => 0x64,
        UI_SET_KEYBIT => 0x65,
        _ => return Ok(()),
    };
    let request = ((1u64) << 30) | ((0x55u64) << 8) | (cmd_nr as u64) | ((4u64) << 16);
    let ret = unsafe { libc::ioctl(fd, request, bit as libc::c_ulong) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn chord_changes_reach_uinput_in_order_with_one_syn_per_frame() {
        let (writer, reader) = UnixDatagram::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut keyboard = KeyboardDevice::dummy();
        keyboard.fd = Some(writer.into());
        let key = |name| crate::keycodes::resolve_keycode(name).unwrap();
        let (shift, a, ctrl, b) = (key("lshift"), key("a"), key("lctrl"), key("b"));
        let shift_a = HashSet::from([shift, a]);
        keyboard.sync(&shift_a);
        keyboard.sync(&shift_a);
        keyboard.sync(&HashSet::from([ctrl, b]));
        drop(keyboard);

        let expected = [
            (1, shift, 1),
            (1, a, 1),
            (0, 0, 0),
            (1, a, 0),
            (1, shift, 0),
            (1, ctrl, 1),
            (1, b, 1),
            (0, 0, 0),
            (1, b, 0),
            (1, ctrl, 0),
            (0, 0, 0),
        ];
        let mut bytes = [0u8; std::mem::size_of::<InputEvent>()];
        for expected_event in expected {
            assert_eq!(reader.recv(&mut bytes).unwrap(), bytes.len());
            // send_event wrote one complete repr(C) InputEvent to this socket.
            let event = unsafe { bytes.as_ptr().cast::<InputEvent>().read_unaligned() };
            assert_eq!((event.ev_type, event.code, event.value), expected_event);
        }
        assert_eq!(
            reader.recv(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn pending_syn_is_retried_when_the_desired_keys_are_already_held() {
        let mut keyboard = KeyboardDevice::dummy();
        let desired = HashSet::from([crate::keycodes::resolve_keycode("a").unwrap()]);
        keyboard.held_keys.clone_from(&desired);
        keyboard.syn_pending = true;
        keyboard.fd = Some(std::fs::File::open("/dev/null").unwrap().into());
        keyboard.sync(&desired);
        assert!(keyboard.syn_pending);

        let (writer, reader) = UnixDatagram::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        keyboard.fd = Some(writer.into());
        keyboard.sync(&desired);
        assert!(!keyboard.syn_pending);
        assert!(keyboard.recorded_key_events().is_empty());
        let mut bytes = [0xff; std::mem::size_of::<InputEvent>()];
        assert_eq!(reader.recv(&mut bytes).unwrap(), bytes.len());
        assert!(bytes.iter().all(|&byte| byte == 0)); // EV_SYN / SYN_REPORT
        keyboard.fd = None;
    }

    #[test]
    fn desired_key_sync_retries_failed_press_and_release() {
        let key_a = crate::keycodes::resolve_keycode("a").unwrap();
        let desired = HashSet::from([key_a]);
        let read_only = std::fs::File::open("/dev/null").unwrap();
        let mut keyboard = KeyboardDevice {
            fd: Some(OwnedFd::from(read_only)),
            held_keys: HashSet::new(),
            syn_pending: false,
            recorded_key_events: Vec::new(),
        };

        keyboard.sync(&desired);
        assert!(!keyboard.held_keys.contains(&key_a));

        let writable = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .unwrap();
        keyboard.fd = Some(OwnedFd::from(writable));
        keyboard.sync(&desired);
        assert!(keyboard.held_keys.contains(&key_a));

        let read_only = std::fs::File::open("/dev/null").unwrap();
        keyboard.fd = Some(OwnedFd::from(read_only));
        keyboard.sync(&HashSet::new());
        assert!(keyboard.held_keys.contains(&key_a));

        let writable = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .unwrap();
        keyboard.fd = Some(OwnedFd::from(writable));
        keyboard.sync(&HashSet::new());
        assert!(!keyboard.held_keys.contains(&key_a));
    }
}
