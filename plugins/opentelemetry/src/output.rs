use alumet::{
    measurement::{MeasurementBuffer, WrappedMeasurementValue},
    metrics::Metric,
    pipeline::elements::{error::WriteError, output::OutputContext},
};
use anyhow::Context;
use opentelemetry_proto::tonic::{
    collector::metrics::v1::{ExportMetricsServiceRequest, metrics_service_client::MetricsServiceClient},
    common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value},
    metrics::v1::{
        Gauge, Metric as OtelMetric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric, number_data_point::Value,
    },
    resource::v1::Resource,
};
use std::{
    collections::{HashMap, HashSet},
    env,
};

use tonic::transport::Channel;

#[derive(Clone)]
pub struct OpenTelemetryOutput {
    use_unit_display_name: bool,
    add_attributes_to_labels: bool,
    prefix: String,
    suffix: String,
    collector_host: String,
    // Names of the metrics whose values are differences (see Config.delta_metrics).
    delta_metrics: HashSet<String>,
    // Map where the key is the full metric name (including prefix/suffix)
    metric_map: HashMap<String, OtelMetric>,
    client: Option<MetricsServiceClient<Channel>>,
}

impl OpenTelemetryOutput {
    pub fn new(
        use_unit_display_name: bool,
        add_attributes_to_labels: bool,
        prefix: String,
        suffix: String,
        collector_host: String,
        delta_metrics: Vec<String>,
    ) -> anyhow::Result<OpenTelemetryOutput> {
        Ok(Self {
            use_unit_display_name,
            add_attributes_to_labels,
            prefix,
            suffix,
            collector_host,
            delta_metrics: delta_metrics.into_iter().collect(),
            metric_map: HashMap::new(),
            client: None,
        })
    }

    fn get_or_init_client(&mut self) -> anyhow::Result<&mut MetricsServiceClient<Channel>> {
        if self.client.is_none() {
            let channel = Channel::from_shared(self.collector_host.clone())
                .context("Invalid collector host URI")?
                .connect_lazy();
            self.client = Some(MetricsServiceClient::new(channel));
        }
        Ok(self.client.as_mut().unwrap())
    }
}

impl alumet::pipeline::Output for OpenTelemetryOutput {
    fn write(&mut self, measurements: &MeasurementBuffer, ctx: &OutputContext) -> Result<(), WriteError> {
        if measurements.is_empty() {
            return Ok(());
        }

        self.metric_map.clear();

        for m in measurements {
            let full_metric = ctx
                .metrics
                .by_id(&m.metric)
                .with_context(|| format!("Unknown metric {:?}", m.metric))
                .map_err(WriteError::from)?;

            let metric_name = format!("{}{}{}", self.prefix, full_metric.name, self.suffix);

            // Prepare Attributes for this specific data point
            let mut attributes = vec![
                make_kv("resource_kind", m.resource.kind().to_string()),
                make_kv("resource_id", m.resource.id_string().unwrap_or("empty".to_string())),
                make_kv("resource_consumer_kind", m.consumer.kind().to_string()),
                make_kv(
                    "resource_consumer_id",
                    m.consumer.id_string().unwrap_or("empty".to_string()),
                ),
            ];

            if self.add_attributes_to_labels {
                for (key, value) in m.attributes() {
                    // the poll interval is handled separately below (only for delta metrics)
                    if key == alumet::measurement::POLL_INTERVAL_ATTRIBUTE {
                        continue;
                    }
                    let v = value.to_string();
                    let v = if v.is_empty() { "empty".to_string() } else { v };
                    attributes.push(make_kv(key, v));
                }
            }

            attributes.sort_by(|a, b| a.key.cmp(&b.key));

            // Attach the poll interval to delta metrics (see Config.delta_metrics):
            // from the tag of the buffer, which is also restored for relayed measurements.
            if self.delta_metrics.contains(full_metric.name.as_str()) {
                if let Some(interval) = ctx.poll_interval_for(measurements, m) {
                    attributes.push(make_kv(alumet::measurement::POLL_INTERVAL_ATTRIBUTE, interval));
                }
            }

            let time_unix_nano = m
                .timestamp
                .duration_since(std::time::UNIX_EPOCH.into())
                .map_err(|e| anyhow::anyhow!("invalid timestamp: {e}"))?
                .as_nanos() as u64;

            let data_point = NumberDataPoint {
                attributes,
                start_time_unix_nano: 0,
                time_unix_nano,
                value: Some(Value::AsDouble(m.value.as_f64())),
                ..Default::default()
            };

            // Lookup for the metric_name entry in the map, or create one if it doesn't exist
            let entry = self
                .metric_map
                .entry(metric_name.clone())
                .or_insert_with(|| OtelMetric {
                    name: metric_name,
                    description: full_metric.description.to_string(),
                    unit: get_unit_string(full_metric, self.use_unit_display_name),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: Vec::new(),
                    })),
                    ..Default::default()
                });

            // Push the data point to the existing (or new) OtelMetric
            if let Some(metric::Data::Gauge(ref mut gauge)) = entry.data {
                gauge.data_points.push(data_point);
            }
        }

        // Expose the poll interval of the source that produced these measurements
        // as a dedicated gauge (one data point per source), so that it can be used in
        // calculations without depending on the rate of the measurements themselves.
        if let Some(tag) = &measurements.producer {
            if let Some(interval) = tag.poll_interval {
                let mut attributes = vec![
                    make_kv("source_plugin", tag.name.plugin()),
                    make_kv("source_name", tag.name.source()),
                ];
                // on a relay server, distinguish the sources of different clients
                if let Some((_, client)) = measurements
                    .iter()
                    .find_map(|p| p.attributes().find(|(k, _)| *k == "relay_client"))
                {
                    attributes.push(make_kv("relay_client", client.to_string()));
                }
                attributes.sort_by(|a, b| a.key.cmp(&b.key));

                let time_unix_nano = measurements
                    .iter()
                    .last()
                    .map(|p| {
                        p.timestamp
                            .duration_since(std::time::UNIX_EPOCH.into())
                            .map(|d| d.as_nanos() as u64)
                            .map_err(|e| anyhow::anyhow!("invalid timestamp: {e}"))
                    })
                    .transpose()
                    .map_err(WriteError::from)?
                    .unwrap_or_default();

                let data_point = NumberDataPoint {
                    attributes,
                    start_time_unix_nano: 0,
                    time_unix_nano,
                    value: Some(Value::AsDouble(interval.as_millis() as f64)),
                    ..Default::default()
                };

                // same spelling as the attribute, so metric and attribute share one name
                let name = alumet::measurement::POLL_INTERVAL_ATTRIBUTE.to_string();
                let entry = self.metric_map.entry(name.clone()).or_insert_with(|| OtelMetric {
                    name,
                    description: "Poll interval of the source that produced the measurements, in milliseconds."
                        .to_string(),
                    unit: String::new(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: Vec::new(),
                    })),
                    ..Default::default()
                });
                if let Some(metric::Data::Gauge(ref mut gauge)) = entry.data {
                    gauge.data_points.push(data_point);
                }
            }
        }

        // Convert the Map values into a Vector
        let otel_metrics: Vec<OtelMetric> = self.metric_map.values().cloned().collect();

        // Build and Send Request
        let scope = InstrumentationScope {
            name: "alumet".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            attributes: vec![make_kv("tool", "alumet")],
            ..Default::default()
        };

        let resource = Resource {
            attributes: vec![make_kv("service.name", "alumet-otlp-grpc")],
            ..Default::default()
        };

        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(resource),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(scope),
                    metrics: otel_metrics,
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        };

        let client = self.get_or_init_client().map_err(WriteError::from)?;

        tokio::runtime::Handle::current()
            .block_on(client.export(request))
            .with_context(|| "Failed to export metrics via gRPC")
            .map_err(WriteError::from)?;

        Ok(())
    }
}

fn make_kv(key: impl Into<String>, value: impl Into<String>) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.into())),
        }),
    }
}

fn get_unit_string(full_metric: &Metric, use_unit_display_name: bool) -> String {
    if use_unit_display_name {
        full_metric.unit.display_name()
    } else {
        full_metric.unit.unique_name()
    }
}
