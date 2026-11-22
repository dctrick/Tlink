use crate::FRAME_LEN;

pub struct FrameAssembler {
    pending: Vec<f32>,
    read:    usize,
}

impl Default for FrameAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameAssembler {
    pub fn new() -> Self {
        Self { pending: Vec::with_capacity(FRAME_LEN * 8), read: 0 }
    }

    pub fn buffer(&mut self) -> &mut Vec<f32> {
        self.compact();
        &mut self.pending
    }

    pub fn available_frames(&self) -> usize {
        (self.pending.len() - self.read) / FRAME_LEN
    }

    pub fn pop(&mut self, frame: &mut [f32; FRAME_LEN]) -> bool {
        if self.pending.len() - self.read < FRAME_LEN {
            return false;
        }

        frame.copy_from_slice(&self.pending[self.read..self.read + FRAME_LEN]);
        self.read += FRAME_LEN;
        true
    }

    pub fn flush_padded(&mut self, frame: &mut [f32; FRAME_LEN]) -> bool {
        let remaining = self.pending.len() - self.read;

        if remaining == 0 {
            return false;
        }

        let take = remaining.min(FRAME_LEN);
        frame[..take].copy_from_slice(&self.pending[self.read..self.read + take]);
        frame[take..].iter_mut().for_each(|sample| *sample = 0.0);
        self.read += take;
        true
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.read = 0;
    }

    fn compact(&mut self) {
        if self.read == 0 {
            return;
        }

        self.pending.drain(..self.read);
        self.read = 0;
    }
}
