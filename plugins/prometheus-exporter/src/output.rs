use alumet::{
    measurement::{MeasurementBuffer, WrappedMeasurementValue},
    metrics::Metric,
    pipeline::elements::{error::WriteError, output::OutputContext},
};
use anyhow::Context;
use prometheus_client::{
    metrics::{family::Family, gauge::Gauge},
    registry::Registry,
};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{Arc, atomic::AtomicU64},
};
use tokio::sync::RwLock;

#[derive(Clone)]
pub struct MetricState {
    pub registry: Arc<RwLock<Registry>>,
    metrics: Arc<RwLock<HashMap<String, Family<Vec<(String, String)>, Gauge<f64, AtomicU64>>>>>,
}

#[derive(Clone)]
pub struct PrometheusOutput {
    pub state: MetricState,
    add_attributes_to_labels: bool,
    prefix: String,
    suffix: String,
    // Names of the metrics whose values are differences (see Config.delta_metrics).
    delta_metrics: HashSet<String>,
    pub addr: SocketAddr,
}

impl PrometheusOutput {
    pub fn new(
        add_attributes_to_labels: bool,
        port: u16,
        host: String,
        prefix: String,
        suffix: String,
        delta_metrics: Vec<String>,
    ) -> anyhow::Result<PrometheusOutput> {
        // Create metric state
        let registry = Arc::new(RwLock::new(Registry::default()));
        let metrics = Arc::new(RwLock::new(HashMap::new()));
        let state = MetricState { registry, metrics };

        // Configure the HTTP server to expose the metrics
        let addr: SocketAddr = format!("{}:{}", host, port)
            .parse()
            .context("Invalid host:port configuration")?;

        Ok(Self {
            state,
            add_attributes_to_labels,
            prefix,
            suffix,
            delta_metrics: delta_metrics.into_iter().collect(),
            addr,
        })
    }
}

impl alumet::pipeline::Output for PrometheusOutput {
    fn write(&mut self, measurements: &MeasurementBuffer, ctx: &OutputContext) -> Result<(), WriteError> {
        if measurements.is_empty() {
            return Ok(());
        }

        // Ensure threads reading and writing are handled correctly
        let mut metrics = self.state.metrics.blocking_write();
        let mut registry = self.state.registry.blocking_write();

        for m in measurements {
            // Configure the name of the metric
            let full_metric = ctx
                .metrics
                .by_id(&m.metric)
                .with_context(|| format!("Unknown metric {:?}", m.metric))?;
            let metric_name = sanitize_name(format!("{}{}{}", self.prefix, full_metric.name.clone(), self.suffix));

            // Create the default labels for all metrics and optionally add attributes
            let mut labels = vec![
                ("resource_kind".to_string(), m.resource.kind().to_string()),
                ("resource_id".to_string(), m.resource.id_string().unwrap_or_default()),
                ("resource_consumer_kind".to_string(), m.consumer.kind().to_string()),
                (
                    "resource_consumer_id".to_string(),
                    m.consumer.id_string().unwrap_or_default(),
                ),
            ];
            if self.add_attributes_to_labels {
                // Add attributes as labels
                for (key, value) in m.attributes() {
                    // the poll interval is handled separately below (only for delta metrics)
                    if key == alumet::measurement::POLL_INTERVAL_ATTRIBUTE {
                        continue;
                    }
                    let key = sanitize_name(key.to_owned());
                    labels.push((key, value.to_string()));
                }
            }
            labels.sort_by(|a, b| a.0.cmp(&b.0));

            // Attach the poll interval to delta metrics (see Config.delta_metrics):
            // from the tag of the buffer, which is also restored for relayed measurements.
            if self.delta_metrics.contains(full_metric.name.as_str()) {
                if let Some(interval) = ctx.poll_interval_for(measurements, m) {
                    labels.push((alumet::measurement::POLL_INTERVAL_ATTRIBUTE.to_string(), interval));
                }
            }

            // Each family vector contains a metric with all associated metrics and differentiated by the labels
            let family = if let Some(family) = metrics.get(&metric_name) {
                family
            } else {
                let unit_string = get_unit_string(full_metric);
                let family = Family::<Vec<(String, String)>, Gauge<f64, AtomicU64>>::default();

                register_family(
                    &mut registry,
                    metric_name.clone(),
                    &full_metric.description,
                    unit_string,
                    family.clone(),
                );

                metrics.insert(metric_name.clone(), family.clone());
                // Check that it was correctly registered
                metrics
                    .get(&metric_name)
                    .ok_or_else(|| WriteError::Fatal(anyhow::anyhow!("Failed to retrieve metric after registration")))?
            };

            // Update metric value
            let gauge = family.get_or_create(&labels);
            gauge.set(m.value.as_f64());
        }

        // Expose the poll interval of the source that produced these measurements
        // as a dedicated gauge (one series per source), so that it can be used in
        // calculations without depending on the rate of the measurements themselves.
        if let Some(tag) = &measurements.producer {
            if let Some(interval) = tag.poll_interval {
                let name = alumet::measurement::POLL_INTERVAL_ATTRIBUTE;
                let family = if let Some(family) = metrics.get(name) {
                    family
                } else {
                    let family = Family::<Vec<(String, String)>, Gauge<f64, AtomicU64>>::default();
                    register_family(
                        &mut registry,
                        name.to_string(),
                        "Poll interval of the source that produced the measurements, in milliseconds.",
                        String::new(),
                        family.clone(),
                    );
                    metrics.insert(name.to_string(), family.clone());
                    metrics
                        .get(name)
                        .ok_or_else(|| WriteError::Fatal(anyhow::anyhow!("Failed to retrieve metric after registration")))?
                };
                set_poll_interval(family, tag, measurements, interval);
            }
        }

        Ok(())
    }
}

/// The label set of the poll interval gauge: one series per source,
/// disambiguated by client on a relay server (relay_client attribute, added by the relay plugin).
fn poll_interval_labels(
    tag: &alumet::measurement::SourceTag,
    measurements: &MeasurementBuffer,
) -> Vec<(String, String)> {
    let mut labels = vec![
        (
            "source_plugin".to_string(),
            sanitize_name(tag.name.plugin().to_owned()),
        ),
        (
            "source_name".to_string(),
            sanitize_name(tag.name.source().to_owned()),
        ),
    ];
    if let Some((_, client)) = measurements
        .iter()
        .find_map(|p| p.attributes().find(|(k, _)| *k == "relay_client"))
    {
        labels.push(("relay_client".to_string(), client.to_string()));
    }
    labels
}

fn set_poll_interval(
    family: &Family<Vec<(String, String)>, Gauge<f64, AtomicU64>>,
    tag: &alumet::measurement::SourceTag,
    measurements: &MeasurementBuffer,
    interval: std::time::Duration,
) {
    let labels = poll_interval_labels(tag, measurements);
    family.get_or_create(&labels).set(interval.as_millis() as f64);
}

/// Registers a metric family: `register_with_unit` when it has a unit (added as a name
/// suffix), plain `register` otherwise (avoiding the trailing underscore it would add).
fn register_family(
    registry: &mut Registry,
    metric_name: String,
    description: &str,
    unit_string: String,
    family: Family<Vec<(String, String)>, Gauge<f64, AtomicU64>>,
) {
    if unit_string.is_empty() {
        registry.register(metric_name, description, family);
    } else {
        registry.register_with_unit(
            metric_name,
            description,
            prometheus_client::registry::Unit::Other(sanitize_name(unit_string)),
            family,
        );
    }
}

/// Helper function to ensure metric/label names follow Prometheus
/// [naming rules](https://prometheus.io/docs/concepts/data_model/#metric-names-and-labels).
fn sanitize_name(name: String) -> String {
    name.chars()
        .enumerate()
        .map(|(i, c)| {
            if i == 0 {
                if c.is_ascii_alphabetic() { c } else { '_' }
            } else if c.is_ascii_alphanumeric() {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Helper function that returns the metric's unit according to the Prometheus
/// [base units](https://prometheus.io/docs/practices/naming/#base-units) documentation.
fn get_unit_string(full_metric: &Metric) -> String {
    let unit = match &full_metric.unit.base_unit {
        alumet::units::Unit::Ampere => "amperes",
        alumet::units::Unit::Byte => "bytes",
        alumet::units::Unit::Unity => "",
        alumet::units::Unit::Second => "seconds",
        alumet::units::Unit::Watt => "watts",
        alumet::units::Unit::Joule => "joules",
        alumet::units::Unit::Volt => "volts",
        alumet::units::Unit::Hertz => "hertz",
        alumet::units::Unit::DegreeCelsius => "celsius",
        alumet::units::Unit::DegreeFahrenheit => "fahrenheit",
        alumet::units::Unit::WattHour => "watt_hours",
        alumet::units::Unit::Percent => "ratio",
        alumet::units::Unit::Custom {
            unique_name,
            display_name: _,
        } => unique_name,
    };
    format!("{}{unit}", full_metric.unit.prefix.unique_name())
}

#[cfg(test)]
mod tests {
    use alumet::{
        measurement::WrappedMeasurementType,
        metrics::Metric,
        units::{PrefixedUnit, Unit, UnitPrefix},
    };

    use crate::output::{get_unit_string, register_family, sanitize_name, set_poll_interval};

    #[test]
    fn test_sanitize_name() {        assert_eq!(sanitize_name("".to_string()), "".to_string());
        assert_eq!(sanitize_name("abc".to_string()), "abc".to_string());
        assert_eq!(sanitize_name("123avc".to_string()), "_23avc".to_string());
        assert_eq!(sanitize_name("cpu_percent_%".to_string()), "cpu_percent__".to_string());
    }

    #[test]
    fn test_get_unit_string() {
        fn new_metric(unit: Unit, prefix: UnitPrefix) -> Metric {
            Metric {
                name: "".to_string(),
                description: "".to_string(),
                value_type: WrappedMeasurementType::F64,
                unit: PrefixedUnit {
                    base_unit: unit,
                    prefix: prefix,
                },
            }
        }

        assert_eq!(
            get_unit_string(&new_metric(Unit::Percent, UnitPrefix::Plain)),
            "ratio".to_string()
        );
        assert_eq!(
            get_unit_string(&new_metric(Unit::Unity, UnitPrefix::Plain)),
            "".to_string()
        );
        assert_eq!(
            get_unit_string(&new_metric(Unit::Byte, UnitPrefix::Kilo)),
            "kilobytes".to_string()
        );
        assert_eq!(
            get_unit_string(&new_metric(Unit::WattHour, UnitPrefix::Nano)),
            "nanowatt_hours".to_string()
        );
    }

    #[test]
    fn unit_carrying_metric_keeps_unit_and_unitless_has_no_trailing_underscore() {
        use prometheus_client::encoding::text::encode;
        use prometheus_client::metrics::{family::Family, gauge::Gauge};
        use prometheus_client::registry::Registry;
        use std::sync::atomic::AtomicU64;

        let mut registry = Registry::default();

        // kernel_cpu_time is milli(Second), so get_unit_string gives "milliseconds"
        let with_unit = Family::<Vec<(String, String)>, Gauge<f64, AtomicU64>>::default();
        with_unit
            .get_or_create(&vec![("cpu_state".to_string(), "idle".to_string())])
            .set(4950.0);
        register_family(
            &mut registry,
            "kernel_cpu_time_alumet".to_string(),
            "busy CPU time",
            "milliseconds".to_string(),
            with_unit,
        );

        let unitless = Family::<Vec<(String, String)>, Gauge<f64, AtomicU64>>::default();
        unitless
            .get_or_create(&vec![("resource_kind".to_string(), "local_machine".to_string())])
            .set(42.0);
        register_family(
            &mut registry,
            "kernel_context_switches_alumet".to_string(),
            "number of context switches",
            String::new(),
            unitless,
        );

        let mut buf = String::new();
        encode(&mut buf, &registry).unwrap();

        assert!(
            buf.contains("kernel_cpu_time_alumet_milliseconds"),
            "unit-carrying metric should regain its unit suffix:\n{buf}"
        );
        assert!(
            buf.contains("# UNIT kernel_cpu_time_alumet_milliseconds"),
            "unit-carrying metric should emit a UNIT line:\n{buf}"
        );
        assert!(
            !buf.contains("kernel_context_switches_alumet_"),
            "unitless metric must not grow a trailing underscore:\n{buf}"
        );
        assert!(
            buf.contains("kernel_context_switches_alumet{"),
            "unitless metric should still be exported:\n{buf}"
        );
    }

    /// A buffer tagged with the poll interval of its source produces a dedicated
    /// `alumet_poll_interval_ms` gauge, labelled by source (and by client on a relay server).
    #[test]
    fn poll_interval_gauge_exported_from_buffer_tag() {
        use alumet::measurement::{MeasurementBuffer, MeasurementPoint, SourceTag, Timestamp, WrappedMeasurementValue};
        use alumet::pipeline::naming::SourceName;
        use alumet::resources::{Resource, ResourceConsumer};
        use prometheus_client::encoding::text::encode;
        use prometheus_client::metrics::{family::Family, gauge::Gauge};
        use prometheus_client::registry::Registry;
        use std::sync::atomic::AtomicU64;

        let tag = SourceTag {
            name: SourceName::from_str("procfs", "kernel"),
            poll_interval: Some(std::time::Duration::from_millis(250)),
        };
        let mut buf = MeasurementBuffer::new();
        let mut point = MeasurementPoint::new_untyped(
            Timestamp::now(),
            alumet::metrics::RawMetricId::from_u64(1),
            Resource::LocalMachine,
            ResourceConsumer::LocalMachine,
            WrappedMeasurementValue::U64(1),
        );
        // points of relayed buffers carry the client identity added by the relay server
        point.add_attr("relay_client", "node-1");
        buf.push(point);

        let family = Family::<Vec<(String, String)>, Gauge<f64, AtomicU64>>::default();
        set_poll_interval(&family, &tag, &buf, tag.poll_interval.unwrap());

        let mut registry = Registry::default();
        registry.register("alumet_poll_interval_ms", "Poll interval of the source, in milliseconds.", family.clone());
        let mut text = String::new();
        encode(&mut text, &registry).unwrap();
        assert!(
            text.contains("alumet_poll_interval_ms{source_plugin=\"procfs\",source_name=\"kernel\",relay_client=\"node-1\"} 250"),
            "expected the poll interval gauge in the exposition:\n{text}"
        );
    }
}
