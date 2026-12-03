//! Byte-level RFB client->server gate for the Bot Desktop WebSocket bridge.
//!
//! noVNC's `viewOnly` is a UI hint; anyone holding the socket could still inject input.
//! This stateful stream parser frames arbitrary WebSocket chunks into RFB messages and drops
//! input messages (`KeyEvent`, `PointerEvent`, `ClientCutText`, `SetDesktopSize`,
//! `QEMU Extended KeyEvent`) whenever `allow_input` returns `false`.

use thiserror::Error;

const HANDSHAKE_LEN: usize = 12 + 1 + 1; // RFB version (12) + security type (1) + ClientInit (1)
const MAX_CUT_TEXT: usize = 256 * 1024;

const SET_ENCODINGS: u8 = 2;
const CLIENT_CUT_TEXT: u8 = 6;
const FENCE: u8 = 248;
const SET_DESKTOP_SIZE: u8 = 251;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RfbFilterError {
    #[error("clipboard message too large")]
    ClipboardTooLarge,
    #[error("unknown RFB client message type {0}")]
    UnknownMessageType(u8),
}

/// Stateful RFB client->server stream filter.
pub struct RfbClientFilter<F> {
    allow_input: F,
    buf: Vec<u8>,
    handshake_left: usize,
}

impl<F> RfbClientFilter<F>
where
    F: FnMut() -> bool,
{
    pub fn new(allow_input: F) -> Self {
        Self {
            allow_input,
            buf: Vec::new(),
            handshake_left: HANDSHAKE_LEN,
        }
    }

    /// Feed an arbitrary chunk of client bytes and return the bytes allowed to reach Xvnc.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<u8>, RfbFilterError> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();

        if self.handshake_left > 0 {
            let take = self.handshake_left.min(self.buf.len());
            if take > 0 {
                let mut head = self.buf.drain(..take).collect::<Vec<u8>>();
                // Force ClientInit shared-flag (the 14th handshake byte) to 1 so viewers never
                // disconnect the agent's watcher or other observers.
                if self.handshake_left - take == 0 {
                    if let Some(last) = head.last_mut() {
                        *last = 0x01;
                    }
                }
                out.extend_from_slice(&head);
                self.handshake_left -= take;
            }
            if self.handshake_left > 0 {
                return Ok(out);
            }
        }

        while !self.buf.is_empty() {
            let Some(length) = self.message_length()? else {
                break;
            };
            if self.buf.len() < length {
                break;
            }
            let msg: Vec<u8> = self.buf.drain(..length).collect();
            if is_input_type(msg[0]) && !(self.allow_input)() {
                continue;
            }
            out.extend_from_slice(&msg);
        }

        Ok(out)
    }

    fn message_length(&self) -> Result<Option<usize>, RfbFilterError> {
        let t = self.buf[0];
        if let Some(fixed) = fixed_message_len(t) {
            return Ok(Some(fixed));
        }
        match t {
            SET_ENCODINGS => {
                if self.buf.len() < 4 {
                    return Ok(None);
                }
                let n = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
                Ok(Some(4 + 4 * n))
            }
            CLIENT_CUT_TEXT => {
                if self.buf.len() < 8 {
                    return Ok(None);
                }
                let n = i32::from_be_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
                let abs_n = i64::from(n).unsigned_abs() as usize;
                if abs_n > MAX_CUT_TEXT {
                    return Err(RfbFilterError::ClipboardTooLarge);
                }
                Ok(Some(8 + abs_n))
            }
            FENCE => {
                if self.buf.len() < 9 {
                    return Ok(None);
                }
                Ok(Some(9 + (self.buf[8] as usize)))
            }
            SET_DESKTOP_SIZE => {
                if self.buf.len() < 8 {
                    return Ok(None);
                }
                Ok(Some(8 + 16 * (self.buf[6] as usize)))
            }
            other => Err(RfbFilterError::UnknownMessageType(other)),
        }
    }
}

fn is_input_type(t: u8) -> bool {
    matches!(t, 4 | 5 | 6 | 251 | 255)
}

fn fixed_message_len(t: u8) -> Option<usize> {
    match t {
        0 => Some(20),  // SetPixelFormat
        3 => Some(10),  // FramebufferUpdateRequest
        4 => Some(8),   // KeyEvent
        5 => Some(6),   // PointerEvent
        150 => Some(10), // EnableContinuousUpdates
        255 => Some(12), // QEMU Extended KeyEvent
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn handshake_bytes(shared_flag: u8) -> Vec<u8> {
        let mut v = b"RFB 003.008\n".to_vec();
        v.push(1); // security type None
        v.push(shared_flag);
        v
    }

    #[test]
    fn handshake_forces_shared_flag_even_across_split_chunks() {
        let mut filter = RfbClientFilter::new(|| false);
        let hs = handshake_bytes(0);
        let p1 = filter.feed(&hs[..13]).unwrap();
        let p2 = filter.feed(&hs[13..]).unwrap();
        let mut combined = Vec::new();
        combined.extend_from_slice(&p1);
        combined.extend_from_slice(&p2);
        assert_eq!(combined.len(), 14);
        assert_eq!(combined[13], 1);
    }

    #[test]
    fn drops_input_when_disallowed_and_forwards_non_input() {
        let allowed = Rc::new(Cell::new(false));
        let flag = Rc::clone(&allowed);
        let mut filter = RfbClientFilter::new(move || flag.get());
        let _ = filter.feed(&handshake_bytes(1)).unwrap();

        // FramebufferUpdateRequest (type 3, 10 bytes) -> always forwarded
        let fbur = vec![3, 0, 0, 0, 0, 0, 3, 0x20, 2, 0x58];
        // KeyEvent (type 4, 8 bytes) -> dropped when disallowed
        let key_evt = vec![4, 1, 0, 0, 0, 0, 0, b'a'];
        // PointerEvent (type 5, 6 bytes) -> dropped when disallowed
        let ptr_evt = vec![5, 1, 0, 10, 0, 20];
        // QEMU Extended KeyEvent (type 255, 12 bytes) -> dropped when disallowed
        let qemu_evt = vec![255, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1];
        // SetDesktopSize (type 251, 8 + 16*1 = 24 bytes) -> dropped when disallowed
        let mut desktop_size = vec![251, 0, 3, 0, 2, 0, 1, 0];
        desktop_size.extend_from_slice(&[0u8; 16]);

        let mut stream = Vec::new();
        stream.extend_from_slice(&fbur);
        stream.extend_from_slice(&key_evt);
        stream.extend_from_slice(&ptr_evt);
        stream.extend_from_slice(&qemu_evt);
        stream.extend_from_slice(&desktop_size);

        let out = filter.feed(&stream).unwrap();
        assert_eq!(out, fbur);

        // Flip lease mid-stream: now input is allowed
        allowed.set(true);
        let out2 = filter.feed(&key_evt).unwrap();
        assert_eq!(out2, key_evt);
    }

    #[test]
    fn frames_variable_length_messages_and_rejects_oversized_clipboard() {
        let mut filter = RfbClientFilter::new(|| true);
        let _ = filter.feed(&handshake_bytes(1)).unwrap();

        // SetEncodings (type 2, 2 encodings = 12 bytes)
        let mut enc = vec![2, 0, 0, 2];
        enc.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(filter.feed(&enc[..3]).unwrap(), Vec::<u8>::new());
        assert_eq!(filter.feed(&enc[3..]).unwrap(), enc);

        // Fence (type 248, 2 payload bytes = 11 bytes)
        let fence = vec![248, 0, 0, 0, 0, 0, 0, 1, 2, 0xAA, 0xBB];
        assert_eq!(filter.feed(&fence).unwrap(), fence);

        // Oversized ClientCutText
        let mut bad_cut = vec![6, 0, 0, 0];
        bad_cut.extend_from_slice(&((MAX_CUT_TEXT as i32) + 1).to_be_bytes());
        assert_eq!(
            filter.feed(&bad_cut).unwrap_err(),
            RfbFilterError::ClipboardTooLarge
        );
    }

    #[test]
    fn rejects_unknown_message_type() {
        let mut filter = RfbClientFilter::new(|| true);
        let _ = filter.feed(&handshake_bytes(1)).unwrap();
        assert_eq!(
            filter.feed(&[99, 1, 2, 3]).unwrap_err(),
            RfbFilterError::UnknownMessageType(99)
        );
    }
}
