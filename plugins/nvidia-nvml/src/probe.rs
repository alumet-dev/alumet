use anyhow::{Context, anyhow};
use nvml_wrapper::{
    enum_wrappers::device::{Clock, TemperatureSensor},
    enums::{device::UsedGpuMemory, gpm::GpmMetricId},
    error::NvmlError,
    struct_wrappers::device::ProcessInfo,
};
use nvml_wrapper_sys::bindings::nvmlGpmSample_t;
use std::{borrow::Cow, time::SystemTime};

use alumet::{
    measurement::{AttributeValue::U64, MeasurementAccumulator, MeasurementPoint, Timestamp},
    pipeline::{Source, elements::error::PollError},
    plugin::util::CounterDiff,
    resources::{Resource, ResourceConsumer},
};

use crate::{
    metrics::{FullMetrics, MinimalMetrics, match_gpm_id_to_attributes},
    nvml::{
        NvmlDevice,
        features::{AvailableVersion, DetectedDevice},
    },
};

pub enum SourceProvider {
    Full(FullMetrics),
    Minimal(MinimalMetrics),
}

/// Measurement source that queries NVML devices.
pub struct FullSource<D: NvmlDevice> {
    /// Internal state to compute the difference between two increments of the counter.
    energy_counter: CounterDiff,
    /// Handle to the GPU, with features information.
    device: DetectedDevice<D>,
    /// Alumet metrics IDs.
    metrics: FullMetrics,
    /// Alumet resource ID.
    resource: Resource,

    /// Last GPM sample handle. None if GPM is not supported.
    previous_gpm_sample: Option<nvmlGpmSample_t>,
    /// List of GPM metrics to monitor.
    gpm_keys: Vec<GpmMetricId>,

    /// Last poll timestamp
    last_poll_timestamp: Option<Timestamp>,
}

/// A minimal measurement source, that only queries basic NVML info in order to be faster.
pub struct MinimalSource<D: NvmlDevice> {
    device: DetectedDevice<D>,
    metrics: MinimalMetrics,
    resource: Resource,

    /// Previous power, to compute the energy
    previous_power: Option<PowerMeasure>,
}

// SAFETY: The pointer `nvmlDevice_t` returned by NVML can be sent between threads.
// NVML is thread-safe according to its documentation.
unsafe impl<D: NvmlDevice> Send for FullSource<D> {}
unsafe impl<D: NvmlDevice> Send for MinimalSource<D> {}

impl<D: NvmlDevice> Drop for FullSource<D> {
    fn drop(&mut self) {
        if let Some(previous_handle) = self.previous_gpm_sample {
            // SAFETY: previous_handle not used after this
            unsafe { self.device.inner.drop_gpm_sample(previous_handle) };
        }
    }
}

// Converts Clock types from an enum to their str equivalent.
fn clock_type_to_str(clock_type: Clock) -> Result<&'static str, NvmlError> {
    match clock_type {
        Clock::SM => Ok("SM"),
        Clock::Video => Ok("Video"),
        Clock::Graphics => Ok("Graphics"),
        Clock::Memory => Ok("Memory"),
    }
}

fn push_mem_usage_per_process<D: NvmlDevice>(
    vec_process_info: Vec<ProcessInfo>,
    timestamp: Timestamp,
    source: &FullSource<D>,
    measurements: &mut MeasurementAccumulator,
    context: &'static str,
) {
    for process_info in vec_process_info {
        match process_info.used_gpu_memory {
            UsedGpuMemory::Unavailable => (),
            UsedGpuMemory::Used(n) => {
                let consumer = ResourceConsumer::Process { pid: process_info.pid };
                let resource = match process_info.gpu_instance_id {
                    // if MIG (Multi Instance GPU) : Resource = GpuPartition, else Resource = GPU
                    None => source.resource.clone(),
                    Some(partition_id) => {
                        let parent_id = Cow::Owned(source.resource.clone().id_string().expect("GPU has no bus ID"));
                        Resource::GpuPartition {
                            parent_id,
                            partition_id,
                        }
                    }
                };

                let mut measurement =
                    MeasurementPoint::new(timestamp, source.metrics.used_gpu_memory, resource, consumer, n)
                        .with_attr("context", context);

                match process_info.compute_instance_id {
                    None => (),
                    Some(id) => {
                        measurement.add_attr("compute_instance_id", U64(id.into()));
                    }
                }

                measurements.push(measurement);
            }
        };
    }
}

impl<D: NvmlDevice> FullSource<D> {
    pub fn new(device: DetectedDevice<D>, metrics: FullMetrics) -> Result<Self, NvmlError> {
        let bus_id = Cow::Owned(device.inner.bus_id().to_owned());
        let gpm_sample = if device.features.gpm_metrics {
            Some(device.inner.create_gpm_sample())
        } else {
            None
        };
        let gpm_keys = metrics.gpm_metrics_ids();
        Ok(FullSource {
            energy_counter: CounterDiff::with_max_value(u64::MAX),
            device,
            metrics,
            resource: Resource::Gpu { bus_id },
            last_poll_timestamp: None,
            previous_gpm_sample: gpm_sample,
            gpm_keys,
        })
    }
}

/// Turns an NVML error returned while polling into a [`PollError`].
///
/// Transient errors let the source poll again on the next tick, instead of
/// stopping it for good. The other errors, such as a lost GPU, stop the source.
fn poll_error(error: NvmlError) -> PollError {
    match error {
        NvmlError::Timeout
        | NvmlError::Unknown
        | NvmlError::IrqIssue
        | NvmlError::InUse
        | NvmlError::InsufficientPower
        | NvmlError::InsufficientMemory
        | NvmlError::NoData => PollError::CanRetry(error.into()),
        _ => PollError::Fatal(error.into()),
    }
}

impl<D: NvmlDevice> Source for FullSource<D> {
    fn poll(&mut self, measurements: &mut MeasurementAccumulator, timestamp: Timestamp) -> Result<(), PollError> {
        let features = &self.device.features;
        let device = &self.device.inner;
        let clock_types = [Clock::Graphics, Clock::SM, Clock::Memory, Clock::Video];

        // no consumer, we just monitor the device here
        let consumer = ResourceConsumer::LocalMachine;

        if features.total_energy_consumption {
            // the difference in milliJoules
            let diff = self
                .energy_counter
                .update(device.total_energy_consumption().map_err(poll_error)?)
                .difference();
            if let Some(milli_joules) = diff {
                // the difference is 0 when the registry hasn't been updated yet
                // the frequency of the registry update depends on devices, most
                // of the time between 20ms and 100ms. So this case happens when
                // the poll frequency is higher than this update frequency. In this
                // case, we don't push measurements.
                // note that it doesn't cover the case of a GPU off
                if milli_joules > 0 {
                    // if meaningful (we need at least two measurements), push
                    measurements.push(MeasurementPoint::new(
                        timestamp,
                        self.metrics.total_energy_consumption,
                        self.resource.clone(),
                        consumer.clone(),
                        milli_joules as f64,
                    ))
                }
            }
        }

        // Get power consumption in milliWatts
        if features.instant_power {
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.instant_power,
                self.resource.clone(),
                consumer.clone(),
                device.power_usage().map_err(poll_error)? as u64,
            ))
        }

        // Get temperature of GPU in °C
        if features.temperature_gpu {
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.temperature_gpu,
                self.resource.clone(),
                consumer.clone(),
                device.temperature(TemperatureSensor::Gpu).map_err(poll_error)? as u64,
            ));
        }

        // Get the current utilization rates memory for this device major subsystems in percentage
        if features.major_utilization {
            let u = device.utilization_rates().map_err(poll_error)?;
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.major_utilization_gpu,
                self.resource.clone(),
                consumer.clone(),
                u.gpu as u64,
            ));
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.major_utilization_memory,
                self.resource.clone(),
                consumer.clone(),
                u.memory as u64,
            ));
        }

        // Get the current memory information for this device in Bytes
        if features.memory_info {
            let device_memory_info = device.memory_info().map_err(poll_error)?;
            measurements.push(
                MeasurementPoint::new(
                    timestamp,
                    self.metrics.memory_info,
                    self.resource.clone(),
                    consumer.clone(),
                    device_memory_info.free,
                )
                .with_attr("kind", "free"),
            );
            // According to NVIDIA documentation, system-reserved memory field
            // only exists from v510 of NVML onward
            measurements.push(
                MeasurementPoint::new(
                    timestamp,
                    self.metrics.memory_info,
                    self.resource.clone(),
                    consumer.clone(),
                    device_memory_info.reserved,
                )
                .with_attr("kind", "reserved"),
            );
            measurements.push(
                MeasurementPoint::new(
                    timestamp,
                    self.metrics.memory_info,
                    self.resource.clone(),
                    consumer.clone(),
                    device_memory_info.total,
                )
                .with_attr("kind", "total"),
            );
            measurements.push(
                MeasurementPoint::new(
                    timestamp,
                    self.metrics.memory_info,
                    self.resource.clone(),
                    consumer.clone(),
                    device_memory_info.used,
                )
                .with_attr("kind", "used"),
            );
        }

        // Get the current utilization and sampling size in μs for the decoder
        if features.decoder_utilization {
            let u = device.decoder_utilization().map_err(poll_error)?;
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.decoder_utilization,
                self.resource.clone(),
                consumer.clone(),
                u.utilization as u64,
            ));
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.decoder_sampling_period_us,
                self.resource.clone(),
                consumer.clone(),
                u.sampling_period as u64,
            ));
        }

        // Get the current utilization and sampling size in μs for the encoder
        if features.encoder_utilization {
            let u = device.encoder_utilization().map_err(poll_error)?;
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.encoder_utilization,
                self.resource.clone(),
                consumer.clone(),
                u.utilization as u64,
            ));
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.encoder_sampling_period_us,
                self.resource.clone(),
                consumer.clone(),
                u.sampling_period as u64,
            ));
        }

        let n_compute_processes = match features.running_compute_processes {
            AvailableVersion::Latest => Some(device.running_compute_processes_count().map_err(poll_error)?),
            AvailableVersion::V2 => Some(device.running_compute_processes_count_v2().map_err(poll_error)?),
            AvailableVersion::None => None,
        };
        if let Some(n) = n_compute_processes {
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.running_compute_processes,
                self.resource.clone(),
                consumer.clone(),
                n as u64,
            ));
        }

        let n_graphic_processes = match features.running_graphics_processes {
            AvailableVersion::Latest => Some(device.running_graphics_processes_count().map_err(poll_error)?),
            AvailableVersion::V2 => Some(device.running_graphics_processes_count_v2().map_err(poll_error)?),
            AvailableVersion::None => None,
        };
        if let Some(n) = n_graphic_processes {
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.running_graphics_processes,
                self.resource.clone(),
                consumer.clone(),
                n as u64,
            ));
        }

        if features.used_gpu_memory {
            // fetching correct version for compute processes and graphics processes
            let running_compute_processes = match features.running_compute_processes {
                AvailableVersion::Latest => Some(device.running_compute_processes().map_err(poll_error)?),
                AvailableVersion::V2 => Some(device.running_compute_processes_v2().map_err(poll_error)?),
                AvailableVersion::None => None,
            };
            let running_graphics_processes = match features.running_graphics_processes {
                AvailableVersion::Latest => Some(device.running_graphics_processes().map_err(poll_error)?),
                AvailableVersion::V2 => Some(device.running_graphics_processes_v2().map_err(poll_error)?),
                AvailableVersion::None => None,
            };

            if let Some(vec_process_info_compute) = running_compute_processes {
                push_mem_usage_per_process(vec_process_info_compute, timestamp, self, measurements, "compute");
            }

            if let Some(vec_process_info_graphics) = running_graphics_processes {
                push_mem_usage_per_process(vec_process_info_graphics, timestamp, self, measurements, "graphics");
            }
        }

        // Collection of the device processes-scoped measurements
        if features.process_utilization_stats {
            if let Some(last_poll_timestamp) = self.last_poll_timestamp {
                let unix_ts = last_poll_timestamp
                    .duration_since(SystemTime::UNIX_EPOCH.into())?
                    .as_secs();

                let processes_samples = device
                    .process_utilization_stats(unix_ts)
                    .context("process_utilization_stats failed")?;

                for process_sample in processes_samples {
                    let consumer = ResourceConsumer::Process {
                        pid: process_sample.pid,
                    };
                    measurements.push(MeasurementPoint::new(
                        timestamp,
                        self.metrics.sm_utilization,
                        self.resource.clone(),
                        consumer.clone(),
                        process_sample.sm_util as u64,
                    ));
                    // Frame buffer memory utilization
                    measurements.push(MeasurementPoint::new(
                        timestamp,
                        self.metrics.major_utilization_memory,
                        self.resource.clone(),
                        consumer.clone(),
                        process_sample.mem_util as u64,
                    ));
                    // Encoder utilization
                    measurements.push(MeasurementPoint::new(
                        timestamp,
                        self.metrics.encoder_utilization,
                        self.resource.clone(),
                        consumer.clone(),
                        process_sample.enc_util as u64,
                    ));
                    // Decoder utilization
                    measurements.push(MeasurementPoint::new(
                        timestamp,
                        self.metrics.decoder_utilization,
                        self.resource.clone(),
                        consumer.clone(),
                        process_sample.dec_util as u64,
                    ));
                }
            }
            self.last_poll_timestamp = Some(timestamp);
        }

        // Get clock frequency for all clock types, in Hertz
        if features.clock_info {
            for clock_type in clock_types {
                measurements.push(
                    MeasurementPoint::new(
                        timestamp,
                        self.metrics.clock_info,
                        self.resource.clone(),
                        consumer.clone(),
                        (device.clock_info(clock_type).map_err(poll_error)? * 1_000_000) as u64,
                    )
                    .with_attr("clock_type", clock_type_to_str(clock_type)?),
                );
            }
        }

        // Get the current power cap (power management limit), in milliWatts
        if features.power_limit {
            measurements.push(MeasurementPoint::new(
                timestamp,
                self.metrics.power_limit,
                self.resource.clone(),
                consumer.clone(),
                device.power_management_limit().map_err(poll_error)? as u64,
            ));
        }

        // Push requested GPM metrics
        if features.gpm_metrics
            && !self.gpm_keys.is_empty()
            && let Some(previous_sample) = self.previous_gpm_sample
        {
            // creating a new sample
            let new_sample = device.create_gpm_sample();
            // Computing metrics between previous and current sample. This will not drop the samples
            let gpm_metrics = device
                .gpm_metrics_get(previous_sample, new_sample, self.gpm_keys.as_slice())
                .map_err(poll_error)?;
            for gpm_metric in gpm_metrics {
                let Ok(gpm_metric_result) = gpm_metric else { continue };
                let gpm_id = gpm_metric_result.clone().metric_id;
                let gpm_value = gpm_metric_result.value;

                if let Some(&alumet_metric) = {
                    let metrics = &self.metrics;
                    metrics.gpm_metrics.get(&gpm_id)
                } {
                    // pushing the gpm metric, with the corresponding alumet metric id and attributes
                    measurements.push(
                        MeasurementPoint::new(
                            timestamp,
                            alumet_metric,
                            self.resource.clone(),
                            consumer.clone(),
                            gpm_value as u64,
                        )
                        .with_attr_vec(match_gpm_id_to_attributes(&gpm_id)),
                    )
                }
            }
            // replace previous sample by the new one
            self.previous_gpm_sample = Some(new_sample);
            // we can now drop the previous sample
            // SAFETY: previous_sample not used after this
            unsafe { device.drop_gpm_sample(previous_sample) };
        }

        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.energy_counter.reset();
        self.last_poll_timestamp = None;
        Ok(())
    }
}

struct PowerMeasure {
    t: Timestamp,
    power: u32,
}

impl<D: NvmlDevice> MinimalSource<D> {
    pub fn new(device: DetectedDevice<D>, metrics: MinimalMetrics) -> anyhow::Result<Self> {
        let bus_id = Cow::Owned(device.inner.bus_id().to_owned());
        if !device.features.instant_power {
            return Err(anyhow!(
                "minimal mode cannot be used on GPU {}: nvmlDeviceGetPowerUsage is not supported",
                device.inner
            ));
        }
        Ok(Self {
            device,
            metrics,
            resource: Resource::Gpu { bus_id },
            previous_power: None,
        })
    }
}

impl<D: NvmlDevice> Source for MinimalSource<D> {
    fn poll(&mut self, measurements: &mut MeasurementAccumulator, timestamp: Timestamp) -> Result<(), PollError> {
        let device = &self.device.inner;

        // no consumer, we just monitor the device here
        let consumer = ResourceConsumer::LocalMachine;
        let power = device.power_usage().map_err(poll_error)?;
        measurements.push(MeasurementPoint::new(
            timestamp,
            self.metrics.instant_power,
            self.resource.clone(),
            consumer.clone(),
            power as u64,
        ));

        // Estimate the energy consumption.
        let current_power = PowerMeasure { t: timestamp, power };
        if let Some(previous) = &self.previous_power {
            // the current power is equal to previous power when the registry
            // hasn't been updated yet. The frequency of the registry update
            // depends on devices, most of the time between 20ms and 100ms.
            // So this case happens when the poll frequency is higher than this
            // update frequency. In this case, we don't push measurements.
            // note that it doesn't cover the case of a GPU off
            if current_power.power > previous.power {
                let energy = current_power.compute_energy(previous).unwrap();
                measurements.push(MeasurementPoint::new(
                    timestamp,
                    self.metrics.total_energy_consumption,
                    self.resource.clone(),
                    consumer.clone(),
                    energy,
                ));
            }
            self.previous_power = Some(current_power);
        } else {
            self.previous_power = Some(current_power);
        }
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.previous_power = None;
        Ok(())
    }
}

impl PowerMeasure {
    /// Computes an energy from a power, using as time the time elapsed between
    /// the current timestamp and the previous timestamp.
    ///
    /// This function first computes the time elapsed between two timestamps.
    /// It return an error if it's not possible
    /// The energy is computed using a discrete integral with the formula: Energy = ((Power(t0) + Power(t1)) / 2) * Δt
    fn compute_energy(&self, previous: &PowerMeasure) -> anyhow::Result<f64> {
        let time_elapsed = self.t.duration_since(previous.t)?.as_secs_f64();
        let energy_consumed = ((self.power + previous.power) as f64) * 0.5 * time_elapsed;
        Ok(energy_consumed)
    }
}

#[cfg(test)]
mod poll_error_tests {
    use super::*;

    #[test]
    fn transient_errors_can_be_retried() {
        for error in [
            NvmlError::Timeout,
            NvmlError::Unknown,
            NvmlError::IrqIssue,
            NvmlError::InUse,
            NvmlError::InsufficientPower,
            NvmlError::InsufficientMemory,
            NvmlError::NoData,
        ] {
            let name = format!("{error:?}");
            assert!(
                matches!(poll_error(error), PollError::CanRetry(_)),
                "{name} should be retried"
            );
        }
    }

    #[test]
    fn other_errors_stop_the_source() {
        for error in [
            NvmlError::GpuLost,
            NvmlError::ResetRequired,
            NvmlError::Uninitialized,
            NvmlError::DriverNotLoaded,
            NvmlError::NotSupported,
            NvmlError::NoPermission,
        ] {
            let name = format!("{error:?}");
            assert!(
                matches!(poll_error(error), PollError::Fatal(_)),
                "{name} should stop the source"
            );
        }
    }
}
