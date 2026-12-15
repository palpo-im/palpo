//! Query evidence for isolated tests on disposable databases only.
//! Queries can contain fixture bind values. Never enable this on private data.
//! Every connection, including replacements, shares its pool's recorder.
//! Keeping it inside QueryHealth preserves the normal recycle policy.
use std::sync::{Arc, Mutex};

use diesel_async::AsyncConnection;

use super::QueryHealth;

#[derive(Clone, Default)]
pub(super) struct Recorder(Arc<Mutex<Option<Vec<String>>>>);

impl Recorder {
    pub(super) fn record(&self, query: impl std::fmt::Display) {
        if let Some(queries) = self.0.lock().unwrap().as_mut() {
            queries.push(query.to_string());
        }
    }
}

pub struct SqlSpy {
    recorder: Recorder,
}

impl SqlSpy {
    pub async fn install() -> Self {
        let pool = crate::DIESEL_POOL
            .get()
            .expect("initialize the test database");
        let recorder = pool.recorder.clone();
        {
            let mut slot = recorder.0.lock().unwrap();
            if slot.is_some() {
                drop(slot);
                panic!("SQL spy already installed");
            }
            *slot = Some(Vec::new());
        }
        let spy = Self { recorder };
        spy.assert_coverage().await;
        spy.reset();
        spy
    }

    pub fn reset(&self) {
        self.recorder.0.lock().unwrap().as_mut().unwrap().clear();
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.recorder.0.lock().unwrap().as_ref().unwrap().clone()
    }

    /// Outside the measured interval, check every slot for custom instrumentation.
    pub async fn assert_coverage(&self) {
        let mut held = Vec::new();
        for _ in 0..crate::status().max_size {
            let mut connection = crate::checkout().await.unwrap();
            let health = connection
                .instrumentation()
                .downcast_ref::<QueryHealth>()
                .expect("query connection lost its health instrumentation");
            assert!(Arc::ptr_eq(&health.recorder.0, &self.recorder.0));
            held.push(connection);
        }
    }

    pub async fn uninstall(self) {
        self.assert_coverage().await;
    }
}

impl Drop for SqlSpy {
    fn drop(&mut self) {
        *self.recorder.0.lock().unwrap() = None;
    }
}
