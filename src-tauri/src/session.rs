//! 从解析开始独占会话，直至全部工作线程退出且终态已发送。
use crate::engine::Control;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub struct Sessions(Arc<Mutex<Option<Arc<Control>>>>);

pub struct Session {
    sessions: Sessions,
    pub control: Arc<Control>,
}

impl Sessions {
    pub fn reserve(&self) -> Result<Session, String> {
        let mut slot = self.0.lock().map_err(|_| "任务状态不可用")?;
        if slot.is_some() {
            return Err("已有任务在进行，取消后请等待其结束".into());
        }
        let control = Arc::new(Control::default());
        *slot = Some(control.clone());
        Ok(Session {
            sessions: self.clone(),
            control,
        })
    }
    pub fn cancel(&self) -> bool {
        self.0
            .lock()
            .ok()
            .is_some_and(|slot| slot.as_ref().is_some_and(|control| control.cancel()))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.sessions.0.lock() {
            if slot
                .as_ref()
                .is_some_and(|ctrl| Arc::ptr_eq(ctrl, &self.control))
            {
                *slot = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_does_not_release_a_live_session() {
        let sessions = Sessions::default();
        let old = sessions.reserve().unwrap();
        assert!(sessions.reserve().is_err());
        assert!(sessions.cancel());
        assert!(old.control.cancelled());
        assert!(sessions.reserve().is_err());
        drop(old);
        let next = sessions.reserve().unwrap();
        assert!(!next.control.cancelled());
    }
}
