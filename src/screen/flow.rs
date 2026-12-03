use super::{Command, MAX_FRAME_BUDGET, MIN_FRAME_BUDGET};

pub(super) struct FlowControl {
    window: u8,
    budget: u32,
    stable: u8,
}

impl Default for FlowControl {
    fn default() -> Self {
        Self {
            window: 2,
            budget: 76 * 1024,
            stable: 0,
        }
    }
}

impl FlowControl {
    pub fn command(&self) -> Command {
        Command::Flow {
            window: self.window,
            budget: self.budget,
        }
    }

    pub fn limited(&self) -> bool {
        self.window == 1
    }

    pub fn observe(&mut self, bytes: usize, wire_ms: f32, link_ms: Option<f32>) -> Option<Command> {
        let previous = (self.window, self.budget);
        if bytes >= 4 * 1024 && wire_ms >= 85.0 {
            let estimate = (bytes as f32 * 60.0 / wire_ms) as u32;
            // 先缩短当前画面的传输时间，避免慢链路堆着过时的拖动反馈。
            self.budget = estimate.min(self.budget * 4 / 5).max(MIN_FRAME_BUDGET);
            self.window = 1;
            self.stable = 0;
        } else if link_ms.is_some_and(|ms| ms >= 180.0) {
            self.budget = self.budget.min(32 * 1024);
            self.window = 1;
            self.stable = 0;
        } else if wire_ms <= 55.0 && link_ms.is_none_or(|ms| ms <= 125.0) {
            // 连续收到快帧后才恢复清晰度，避免临界带宽让画面反复缩放。
            self.stable += 1;
            if self.stable >= 12 {
                self.budget = (self.budget + 8 * 1024).min(MAX_FRAME_BUDGET);
                if self.budget >= 40 * 1024 {
                    self.window = 2;
                }
                self.stable = 0;
            }
        } else {
            self.stable = 0;
        }
        (previous != (self.window, self.budget)).then(|| self.command())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn congestion_shrinks_the_window_and_recovery_is_gradual() {
        let mut flow = FlowControl::default();
        assert!(matches!(
            flow.observe(64 * 1024, 320.0, Some(52.0)),
            Some(Command::Flow {
                window: 1,
                budget: MIN_FRAME_BUDGET
            })
        ));
        for _ in 0..11 {
            assert!(flow.observe(10_000, 14.0, Some(52.0)).is_none());
        }
        assert!(matches!(
            flow.observe(10_000, 14.0, Some(52.0)),
            Some(Command::Flow {
                window: 1,
                budget: 20_480
            })
        ));
        assert!(flow.observe(1000, 0.0, Some(650.0)).is_none());
    }
}
