# Slurm plugin

The `slurm` plugin gathers measurements about Slurm jobs.

## Requirements

- A node with Slurm installed and running.
- The Slurm plugin relies on cgroups for its operation. Knowing that, your slurm cluster should have the cgroups enabled. Refer to the [Slurm documentation](https://slurm.schedmd.com/cgroups.html).

## Metrics

Here are the metrics collected by the plugin's sources.

|Name|Type|Unit|Description|Resource|ResourceConsumer|Attributes|
|----|----|----|-----------|--------|----------------|----------|
|`cpu_time_delta`|CounterDiff|nanoseconds|time spent by the job executing on the CPU|`LocalMachine`|`Cgroup`|see below|
|`cpu_percent`|Gauge|Percent (0 to 100)|`cpu_time_delta / delta_t / n_cores` (all cores used fully = 100%)|`LocalMachine`|`Cgroup`|see below|
|`memory_usage`|Gauge|Bytes|total job's memory usage|`LocalMachine`|`Cgroup`|see below|
|`memory_max`|Gauge|Bytes|Maximum memory available for the cgroup|`LocalMachine`|`Cgroup`|see below|
|`cgroup_memory_anonymous`|Gauge|Bytes|anonymous memory usage|`LocalMachine`|`Cgroup`|see below|
|`cgroup_memory_file`|Gauge|Bytes|memory used to cache filesystem data|`LocalMachine`|`Cgroup`|see below|
|`cgroup_memory_kernel_stack`|Gauge|Bytes|memory allocated to kernel stacks|`LocalMachine`|`Cgroup`|see below|
|`cgroup_memory_pagetables`|Gauge|Bytes|memory reserved for the page tables|`LocalMachine`|`Cgroup`|see below|
|`cgroup_memory_swap_current`|Gauge|Bytes|current swap usage of the cgroup|`LocalMachine`|`Cgroup`|see below|
|`cgroup_memory_swap_max`|Gauge|Bytes|maximum allowed swap usage for the cgroup|`LocalMachine`|`Cgroup`|see below|
|`cgroup_slab_reclaimable`|Gauge|Bytes|Amount of reclaimable kernel slab memory used by the cgroup.|`LocalMachine`|`Cgroup`|see below|
|`cgroup_pswpin`|CounterDiff|Pages|Total number of pages swapped into memory by the cgroup.|`LocalMachine`|`Cgroup`|see below|
|`cgroup_pswpout`|CounterDiff|Pages|Total number of pages swapped out of memory by the cgroup.|`LocalMachine`|`Cgroup`|see below|
|`cgroup_pswpin_bytes`|CounterDiff|Bytes|Total size of pages swapped into memory by the cgroup.|`LocalMachine`|`Cgroup`|see below|
|`cgroup_pswpout_bytes`|CounterDiff|Bytes|Total size of pages swapped out of memory by the cgroup.|`LocalMachine`|`Cgroup`|see below|
|`io_pressure_some_total`|CounterDiff|microseconds|IO pressure some total delta (at least one task stalled)|`LocalMachine`|`Cgroup`|none|
|`io_pressure_full_total`|CounterDiff|microseconds|IO pressure full total delta (all tasks stalled)|`LocalMachine`|`Cgroup`|none|
|`cpuset_cpus_effective`|Gauge|Unit|Number of effective logical CPUs available to the cgroup|`LocalMachine`|`Cgroup`|none|

### Attributes

#### Slurm metadata

The measurements produced by the `slurm` plugin have the following attributes:
- `job_id` or `job_sluid`: id of the Slurm job, as an old-fashioned job id (like `10707`) or new SLUID (for example `sABC0F6`).
- `job_step`: step identifier (only present for job steps)
- `job_substep`: substep identifier (only present for job substeps)
- `job_task`: task identifier (only present for job tasks)

Note that `job_step`, `job_substep` and `job_task` only contain the name related to their scope. For instance, step `4` of job `123` has an attribute `job_step = "4"`, not `"123.4"`. See also [§Levels of Detail](#levels-of-detail).

##### Why is there `job_id` and `job_sluid`? Which one will I get?

Since version 26.05, Slurm identifies the jobs with a new identifier, the SLUID. In these more recent versions, the cgroups created for the jobs, which this plugin relies on, only provide the SLUID by default. In that case, you will get the `job_sluid` attribute. It is possible to [configure Slurm to behave like the previous versions](https://slurm.schedmd.com/cgroup.conf.html). In that case, you will get the `job_id` attribute.

The following table summarizes the situation:

|Slurm version|Slurm cgroup config|Job attribute reported by Alumet|
|-------------|------------|-------------|
|>= 26.05     | default    |`job_sluid`         |
|>= 26.05     | `CgroupJobIdPaths=yes`|`job_id` |
|< 26.05      | default    | `job_id`           |

The Alumet Slurm plugin automatically detects in which situation you are.

##### Is ParaStation Slurm (psslurm) supported?

Yes, psslurm is supported. Set `job_cgroup_regex = "psslurm"` in the plugin's configuration to get the proper atributes. See [§Configuration](#configuration).

#### Kind of CPU measurements

The **cpu** measurements have an additional attribute `kind`, which can be one of:
- `total`: time spent in kernel and user mode
- `system`: time spent in kernel mode only
- `user`: time spent in user mode only

## Annotation of the Measurements Provided by Other Plugins

Other plugins, such as the [`process-to-cgroup-bridge`](../../process-to-cgroup-bridge/README.md), can produce measurements related to the cgroups of Slurm jobs.
However, they cannot add job-specific information (such as the job id) to the measurements.

To do that, use the annotation feature of the `slurm` plugin by enabling the following configuration option.

```toml
annotate_foreign_measurements = true
```

Be sure to enable the `slurm` plugin **after** the plugins that produce the measurements that you want to annotate.
For instance, the `slurm` configuration section should be after the `process-to-cgroup-bridge` section.

```toml
[plugins.process-to-cgroup-bridge]
…

[plugins.slurm]
…
```

## Configuration

Here is an example of how to configure this plugin.
Put the following in the configuration file of the Alumet agent (usually `alumet-config.toml`).

```toml
[plugins.slurm]
# Interval between two measurements.
poll_interval = "1s"

# Disable Slurm measurements. If true, no sources will be created.
# This is useful if you only need to use a subpart of the plugin such as cgroups observer or annotation transform.
disable_sources = false

# Interval between two scans of the cgroup v1 hierarchies.
# Only applies to cgroup v1 hierarchies (cgroupv2 supports inotify).
cgroupv1_refresh_interval = "30s"

# Only monitor the cgroups related to slurm jobs.
# If set to false, non-jobs will also be monitored.
ignore_non_jobs = true

# At which level should we measure jobs? The possible levels are:
# - "job": only monitor the top-level cgroup of each job
# - "step": measure jobs and steps
# - "substep": measure jobs, steps and substeps
# - "task": measure jobs, steps, substeps and tasks
jobs_monitoring_level = "job"

# At which level should the plugin emit events destined to other plugins?
# Same levels as `jobs_monitoring_level`.
# No event will be emitted for non-jobs cgroups.
jobs_event_level = "job"

# If true, start the sources in "paused" state.
# This is useful in combination with other plugins that will resume the sources.
add_source_in_pause_state = false

# Regex to apply to cgroup paths to extract job metadata.
#
# Default (if absent): "slurm_auto".
# Possible values:
# - slurm_auto: uses Slurm cgroup paths, detects whether cgroup v1 or v2 is present
# - slurm_cgroup_v1: Slurm on cgroup v1
# - slurm_cgroup_v2: Slurm on cgroup v2
# - psslurm: adapts to ParaStation's psslurm daemon
#
# job_cgroup_regex = "psslurm"
```

## Levels of Detail

Slurm organizes the execution of calculations into several nested levels.
Each level obtain a corresponding Linux control group ("cgroup").

Example:

```txt
job_12/
├─ step_34/
   ├─ substep/
      ├─ task_56/
```

- **job**: the object that the users submit to Slurm.
- **job step**: an execution instance launched within a job. A job can contain several sequential or parallel steps.
- **substep**: sub-step control group. In a typical Slurm installation with cgroup v2, every step gets divided in two parts, which we call "substeps": `user` and `slurm`. The `slurmstepd` program, which manages the step, lives in the `slurm` substep.
- **task**: the smallest unit of a Slurm job, the task to execute.

Change the value of `jobs_monitoring_level` to select the level of details that you need.

For more details about Slurm jobs, please refer to [the official Slurm documentation](https://slurm.schedmd.com/job_launch.html).
