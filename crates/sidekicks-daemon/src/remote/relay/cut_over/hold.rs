//! Only the two paths can race. Charge early data and older relay data against
//! the same receive windows. The existing lane reader alone reassembles messages.

use std::collections::{HashMap, VecDeque};

use sidekicks_contracts::jsonrpc::framing::INITIAL_LANE_CREDIT;
use sidekicks_contracts::jsonrpc::framing::frame::{Frame, LaneId};
use sidekicks_contracts::jsonrpc::framing::incoming::MAX_OPEN_LANES;

#[derive(Default)]
pub(super) struct Hold {
    windows: HashMap<LaneId, Window>,
    sent: HashMap<LaneId, Outstanding>,
    awaiting: usize,
    controls: usize,
    frames: Vec<Frame>,
}

#[derive(Default)]
struct Window {
    spent: u32,
    early: u32,
    closing: bool,
}

#[derive(Default)]
struct Outstanding {
    // Bytes remaining on each message. One grant may cover several messages,
    // or just the prefix of a message longer than the lane's window.
    messages: VecDeque<u32>,
    partial: bool,
}

impl Hold {
    pub(super) fn sent(&mut self, frame: &Frame) {
        match frame {
            Frame::Credit { lane, granted } => {
                if let Some(window) = self.windows.get_mut(lane) {
                    window.spent = window.spent.saturating_sub(*granted);
                }
            }
            Frame::Data {
                lane,
                body,
                is_end,
                closes_lane,
            } => {
                if *closes_lane && *is_end {
                    self.remove(*lane);
                } else {
                    let sent = self.sent.entry(*lane).or_default();
                    let before = sent.messages.len();
                    sent.append(length(body), *is_end);
                    self.awaiting += sent.messages.len() - before;
                }
            }
            Frame::Abort { lane, closes_lane } => {
                if *closes_lane {
                    self.remove(*lane);
                } else if let Some(sent) = self.sent.get_mut(lane) {
                    sent.partial = false;
                }
            }
        }
    }

    pub(super) fn received(&mut self, frame: &Frame) -> bool {
        match frame {
            Frame::Credit { lane, granted } => {
                if let Some(sent) = self.sent.get_mut(lane) {
                    let before = sent.messages.len();
                    sent.credit(*granted);
                    self.awaiting -= before - sent.messages.len();
                }
            }
            Frame::Data {
                lane,
                body,
                is_end,
                closes_lane,
            } => {
                let window = self.windows.entry(*lane).or_default();
                window.spent = window.spent.saturating_add(length(body));
                if !window.within_credit() {
                    return false;
                }
                window.closing |= *closes_lane;
                if *is_end && window.closing {
                    self.windows.remove(lane);
                }
            }
            Frame::Abort { lane, closes_lane } => {
                if *closes_lane {
                    self.windows.remove(lane);
                } else if let Some(window) = self.windows.get_mut(lane) {
                    window.closing = false;
                }
            }
        }
        true
    }

    pub(super) fn push(&mut self, frame: Frame, windows: usize) -> bool {
        let windows = windows.min(MAX_OPEN_LANES + 1);
        match &frame {
            Frame::Data { lane, body, .. } => {
                // RPC messages carry a length prefix. An empty early chunk
                // would let a sender fill the hold without spending credit.
                if body.is_empty() {
                    return false;
                }
                self.windows.entry(LaneId::CONTROL).or_default();
                let window = self.windows.entry(*lane).or_default();
                window.early = window.early.saturating_add(length(body));
                if !window.within_credit() || self.windows.len() > windows {
                    return false;
                }
            }
            Frame::Credit { .. } | Frame::Abort { .. } => {
                if self.controls >= self.awaiting + windows {
                    return false;
                }
                self.controls += 1;
            }
        }
        self.frames.push(frame);
        true
    }

    pub(super) fn drain(&mut self) -> Vec<Frame> {
        std::mem::take(self).frames
    }

    pub(super) fn discard(&mut self) {
        self.frames = Vec::new();
        self.controls = 0;
        self.windows.retain(|_, window| {
            window.early = 0;
            window.spent != 0 || window.closing
        });
    }

    fn remove(&mut self, lane: LaneId) {
        if let Some(sent) = self.sent.remove(&lane) {
            self.awaiting -= sent.messages.len();
        }
    }
}

impl Window {
    fn within_credit(&self) -> bool {
        self.spent.saturating_add(self.early) <= INITIAL_LANE_CREDIT
    }
}

impl Outstanding {
    fn append(&mut self, bytes: u32, end: bool) {
        if self.partial
            && let Some(last) = self.messages.back_mut()
        {
            *last = last.saturating_add(bytes);
        } else {
            self.messages.push_back(bytes);
        }
        self.partial = !end;
    }

    fn credit(&mut self, mut granted: u32) {
        while let Some(bytes) = self.messages.front_mut() {
            if granted < *bytes {
                *bytes -= granted;
                break;
            }
            granted -= *bytes;
            self.messages.pop_front();
        }
    }
}

fn length(bytes: &[u8]) -> u32 {
    u32::try_from(bytes.len()).expect("a decoded frame fits a u32")
}
