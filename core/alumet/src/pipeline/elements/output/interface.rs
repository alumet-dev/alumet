use std::{future::Future, pin::Pin, time::Duration};

use crate::{
    measurement::{MeasurementBuffer, MeasurementPoint, POLL_INTERVAL_ATTRIBUTE},
    metrics::registry::MetricRegistry,
    pipeline::elements::source::SourceStates,
};

use super::error::WriteError;

/// A blocking output that exports measurements to an external entity, like a file or a database.
pub trait Output: Send {
    /// Writes the measurements to the output.
    fn write(&mut self, measurements: &MeasurementBuffer, ctx: &OutputContext) -> Result<(), WriteError>;
}

/// An asynchronous stream of measurements, to be used by an asynchronous output.
pub struct AsyncOutputStream(
    pub Pin<Box<dyn futures::Stream<Item = Result<MeasurementBuffer, StreamRecvError>> + Send>>,
); // TODO make opaque?

pub use crate::pipeline::util::channel::StreamRecvError;
pub type BoxedAsyncOutput = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'static>>;

/// Shared data that can be accessed by outputs.
pub struct OutputContext<'a> {
    pub metrics: &'a MetricRegistry,
    /// Current configuration of the managed sources (poll intervals),
    /// updated when the pipeline is reconfigured (e.g. via socket-control).
    pub sources: &'a SourceStates,
}

impl OutputContext<'_> {
    /// The polling interval that applies to `measurements`, if known.
    ///
    /// The interval comes from the [`SourceTag`](crate::measurement::SourceTag) of the buffer:
    /// it is the value that was in effect when the source flushed, so it is exact per source
    /// (several sources may produce the same metric at different intervals), follows dynamic
    /// reconfigurations, and survives serialization (e.g. relay).
    /// Returns `None` when the buffer has no tag or comes from a source without
    /// a regular polling interval (e.g. manual triggers).
    pub fn poll_interval_of(&self, measurements: &MeasurementBuffer) -> Option<Duration> {
        measurements.producer.as_ref().and_then(|tag| tag.poll_interval)
    }

    /// The poll interval (in milliseconds) to report for a single measurement point,
    /// as a formatted string, or `None` if it cannot be determined.
    ///
    /// This is the helper meant to be used by outputs that expose attributes/labels:
    /// - if the point carries a [`POLL_INTERVAL_ATTRIBUTE`], that value is used,
    ///   as it overrides any other source of information;
    /// - otherwise, the interval is taken from the
    ///   [`SourceTag`](crate::measurement::SourceTag) of the buffer, which is
    ///   preserved across the relay client/server boundary.
    pub fn poll_interval_for(&self, measurements: &MeasurementBuffer, point: &MeasurementPoint) -> Option<String> {
        // points may carry their interval as an attribute, which takes precedence
        if let Some((_, interval)) = point.attributes().find(|(k, _)| *k == POLL_INTERVAL_ATTRIBUTE) {
            return Some(interval.to_string());
        }
        self.poll_interval_of(measurements)
            .map(|interval| interval.as_millis().to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::measurement::{MeasurementPoint, SourceTag, Timestamp, WrappedMeasurementValue};
    use crate::metrics::def::Metric;
    use crate::metrics::duplicate::{DuplicateCriteria, DuplicateReaction};
    use crate::pipeline::naming::SourceName;
    use crate::resources::{Resource, ResourceConsumer};
    use crate::units::Unit;

    use super::*;

    #[test]
    fn poll_interval_for_local_and_relayed_points() {
        // one metric
        let mut registry = MetricRegistry::new();
        let metric = registry
            .register(
                Metric {
                    name: "m".to_owned(),
                    description: String::new(),
                    value_type: crate::measurement::WrappedMeasurementType::U64,
                    unit: Unit::Unity.into(),
                },
                DuplicateCriteria::Strict,
                DuplicateReaction::Error,
            )
            .unwrap();

        let sources = SourceStates::default();
        let ctx = OutputContext {
            metrics: &registry,
            sources: &sources,
        };

        let point = || {
            MeasurementPoint::new_untyped(
                Timestamp::now(),
                metric,
                Resource::LocalMachine,
                ResourceConsumer::LocalMachine,
                WrappedMeasurementValue::U64(1),
            )
        };

        // 1. buffer tagged with an interval snapshot -> exact value from the tag
        let mut tagged = MeasurementBuffer::new();
        tagged.producer = Some(SourceTag {
            name: SourceName::from_str("local", "kernel"),
            poll_interval: Some(Duration::from_millis(250)),
        });
        assert_eq!(ctx.poll_interval_for(&tagged, &point()).as_deref(), Some("250"));

        // 2. untagged buffer -> unknown, do not guess an interval
        let untagged = MeasurementBuffer::new();
        assert_eq!(ctx.poll_interval_for(&untagged, &point()), None);

        // 3. point carrying the interval attribute -> the attribute wins
        let mut relayed = point();
        relayed.add_attr(POLL_INTERVAL_ATTRIBUTE, "777");
        assert_eq!(ctx.poll_interval_for(&untagged, &relayed).as_deref(), Some("777"));
    }
}
