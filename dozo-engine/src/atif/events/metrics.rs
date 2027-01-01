//! Roll up serialized trajectory steps and native session steps separately.

use std::collections::{BTreeMap, BTreeSet};

use atif_json::{Value, json};

use super::{Result, array, extreme, invalid, number, time};

#[derive(Default)]
pub(crate) struct Totals {
    steps: u64,
    calls: u64,
    tokens: BTreeMap<&'static str, u64>,
    cost: Option<f64>,
    missing_cost: bool,
    sources: BTreeSet<String>,
    start: Value,
    end: Value,
}

impl Totals {
    pub fn include_time(&mut self, start: &Value, end: &Value) -> Result<()> {
        extreme(&mut self.start, start, false)?;
        extreme(&mut self.end, end, true)
    }

    fn usage(&mut self, metrics: &Value, calls: u64) -> Result<()> {
        self.calls = self
            .calls
            .checked_add(calls)
            .ok_or_else(|| invalid("call count overflow"))?;
        if metrics.is_null() && calls == 0 {
            return Ok(());
        }
        for key in [
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_write_tokens",
            "reasoning_tokens",
        ] {
            if !metrics[key].is_null() {
                let total = self.tokens.entry(key).or_default();
                *total = total
                    .checked_add(number(&metrics[key])?)
                    .ok_or_else(|| invalid("token count overflow"))?;
            }
        }
        if let Some(cost) = metrics["cost_usd"].as_f64() {
            let total = self.cost.get_or_insert(0.0);
            *total += cost;
            if !total.is_finite() {
                return Err(invalid("cost overflow"));
            }
            if let Some(source) = metrics["cost_source"].as_str() {
                self.sources.insert(source.to_owned());
            }
        } else {
            // An omitted cost is unknown, even when other turns reported one.
            self.missing_cost = true;
        }
        Ok(())
    }

    pub fn include(&mut self, step: &Value) -> Result<()> {
        self.steps += 1;
        self.include_time(&step["start_time"], &step["end_time"])?;
        let explicit = &step["extensions"]["com.harborframework.v1"]["llm_call_count"];
        let calls = if !explicit.is_null() {
            number(explicit)?
        } else {
            let content = array(&step["content"])?
                .iter()
                .any(|p| p["type"] != "action");
            u64::from(
                !step["metrics"].is_null()
                    || (step["source"] == "agent" && (content || !step["stop_reason"].is_null())),
            )
        };
        self.usage(&step["metrics"], calls)?;
        for action in array(&step["actions"])? {
            if !action["metrics"].is_null() {
                self.usage(&action["metrics"], 1)?;
            }
        }
        Ok(())
    }

    pub fn apply(self, target: &mut Value) -> Result<()> {
        let mut totals = json!({"total_steps": self.steps, "total_llm_calls": self.calls});
        for (name, value) in self.tokens {
            totals[format!("total_{name}")] = json!(value);
        }
        if !self.missing_cost
            && let Some(cost) = self.cost
        {
            totals["total_cost_usd"] = json!(cost);
            if self.sources.len() == 1 {
                totals["cost_source"] = json!(self.sources.first());
            }
        }
        if !self.start.is_null() && !self.end.is_null() {
            let elapsed = time(&self.end)? - time(&self.start)?;
            totals["total_duration_ms"] = json!(
                elapsed
                    .num_microseconds()
                    .map_or(elapsed.num_milliseconds() as f64, |us| us as f64 / 1000.0)
            );
            target["start_time"] = self.start;
            target["end_time"] = self.end;
        }
        if target["final_metrics"].is_null() {
            target["final_metrics"] = totals;
        }
        Ok(())
    }
}
