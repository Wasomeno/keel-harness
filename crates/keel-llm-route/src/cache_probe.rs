//! Compare successive wire requests without retaining or emitting their content.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use keel_llm_types::Usage;
use serde_json::Value;

pub struct CacheProbe {
    previous: Mutex<Option<Snapshot>>,
    report: Box<dyn Fn(CacheReport) + Send + Sync>,
}

#[derive(Clone, Copy)]
pub struct CacheReport {
    pub usage: Usage,
    pub previous_age: Option<Duration>,
    pub instructions_changed: bool,
    pub tools_changed: bool,
    pub settings_changed: bool,
    pub previous_input_is_prefix: bool,
    /// A side request (such as compaction) is measured but not compared.
    pub main_request: bool,
}

struct Snapshot {
    at: Instant,
    instructions: u64,
    tools: u64,
    settings: u64,
    input_count: usize,
    input_hash: u64,
}

impl CacheProbe {
    pub fn new(report: impl Fn(CacheReport) + Send + Sync + 'static) -> Self {
        Self {
            previous: Mutex::new(None),
            report: Box::new(report),
        }
    }

    pub(crate) fn start(
        self: &Arc<Self>,
        body: &Value,
        endpoint: &str,
        main_request: bool,
    ) -> Option<CacheSample> {
        // Support both OpenAI Responses (`input` + `instructions`) and
        // OpenAI Chat Completions (`messages`).
        let (items, is_chat) = match body.get("input").and_then(Value::as_array) {
            Some(input) => (input, false),
            None => (body.get("messages").and_then(Value::as_array)?, true),
        };
        let mut report = CacheReport {
            usage: Usage::default(),
            previous_age: None,
            instructions_changed: false,
            tools_changed: false,
            settings_changed: false,
            previous_input_is_prefix: false,
            main_request,
        };
        if main_request {
            let mut previous = self.previous.lock().unwrap_or_else(|e| e.into_inner());
            let old_count = previous.as_ref().map_or(0, |old| old.input_count);
            let mut input_hasher = DefaultHasher::new();
            let mut prefix_hash = input_hasher.finish();
            for (index, item) in items.iter().enumerate() {
                hash_json(item, &mut input_hasher);
                if index + 1 == old_count {
                    prefix_hash = input_hasher.finish();
                }
            }
            let mut settings = DefaultHasher::new();
            endpoint.hash(&mut settings);
            for (key, value) in body.as_object()? {
                if !matches!(key.as_str(), "instructions" | "tools" | "input" | "messages") {
                    key.hash(&mut settings);
                    hash_json(value, &mut settings);
                }
            }
            let instructions_fp = if is_chat {
                let mut sys_hasher = DefaultHasher::new();
                for item in items {
                    if item.get("role").and_then(Value::as_str) == Some("system") {
                        hash_json(item, &mut sys_hasher);
                    } else {
                        break;
                    }
                }
                sys_hasher.finish()
            } else {
                fingerprint(body.get("instructions"))
            };
            let next = Snapshot {
                at: Instant::now(),
                instructions: instructions_fp,
                tools: fingerprint(body.get("tools")),
                settings: settings.finish(),
                input_count: items.len(),
                input_hash: input_hasher.finish(),
            };
            if let Some(old) = previous.as_ref() {
                report.previous_age = Some(next.at.duration_since(old.at));
                report.instructions_changed = old.instructions != next.instructions;
                report.tools_changed = old.tools != next.tools;
                report.settings_changed = old.settings != next.settings;
                report.previous_input_is_prefix =
                    old_count <= items.len() && old.input_hash == prefix_hash;
            }
            *previous = Some(next);
        }
        Some(CacheSample {
            probe: Arc::clone(self),
            report,
        })
    }
}

fn fingerprint(value: Option<&Value>) -> u64 {
    let mut hasher = DefaultHasher::new();
    if let Some(value) = value {
        hash_json(value, &mut hasher);
    }
    hasher.finish()
}

fn hash_json(value: &Value, hasher: &mut DefaultHasher) {
    struct Sink<'a>(&'a mut DefaultHasher);
    impl Write for Sink<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.write(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Sink(hasher), value).expect("serializing JSON to a hash cannot fail");
    hasher.write_u8(0xff); // Not a valid byte in the serialized UTF-8 value.
}

pub(crate) struct CacheSample {
    probe: Arc<CacheProbe>,
    report: CacheReport,
}

impl CacheSample {
    pub(crate) fn usage(&mut self, usage: Usage) {
        self.report.usage.merge(usage);
    }
}

impl Drop for CacheSample {
    fn drop(&mut self) {
        if !self.report.usage.is_zero() {
            (self.probe.report)(self.report);
        }
    }
}
