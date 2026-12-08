use std::fmt::Display;

use alumet::measurement::AttributeValue;
use const_format::formatcp;
use util_cgroups::Cgroup;
use util_cgroups_plugins::job_annotation_transform::JobTagger;
use util_cgroups_plugins::regex::RegexAttributesExtrator;

use crate::config::JobMonitoringLevel;

const SLURM_TASK: &str = "task_(?<task_id>[^/]+)";
const SLURM_SUBSTEP: &str = "(?<substep_id>[^/]+)";
const SLURM_STEP: &str = "step_(?<step_id>[^/]+)";
const SLURM_JOB: &str = formatcp!("({SLURM_JOB_ID}|{SLURM_SLUID})");
const SLURM_JOB_ID: &str = "job_(?<job_id__u64>[0-9]+)";
const SLURM_SLUID: &str = "(?<job_sluid>s[0-9A-Z]+)";
pub const JOB_REGEX_SLURM1: &str = formatcp!("/slurm/uid_(?<user_id__u64>[0-9]+)/{SLURM_JOB}");
pub const JOB_REGEX_SLURM2: &str =
    formatcp!("/slurmstepd.scope/{SLURM_JOB}(/{SLURM_STEP}(/{SLURM_SUBSTEP}(/{SLURM_TASK})?)?)?");

const PSSLURM_USER: &str = "user-(?<user>[^/]+)";
const PSSLURM_JOB: &str = "job-(?<job_id__u64>[0-9]+)";
const PSSLURM_STEP: &str = "step-(?<step_id>[^/]+)";
const PSSLURM_TASKS: &str = "(?<task_id>tasks)";
pub const JOB_REGEX_PSSLURM: &str =
    formatcp!("/slurm/{PSSLURM_USER}/{PSSLURM_JOB}(/{PSSLURM_STEP})?(/{PSSLURM_TASKS})?");

#[derive(Clone)]
pub enum JobCgroupRegexExtractorStrategy {
    /// Parses Slurm cgroup paths. Detects cgroup v1 and cgroup v2 automatically.
    SlurmAuto {
        v1: RegexAttributesExtrator,
        v2: RegexAttributesExtrator,
    },

    /// Uses a fixed regex extractor.
    Fixed(RegexAttributesExtrator),
}

#[derive(Clone)]
pub struct SlurmJobTagger {
    strategy: JobCgroupRegexExtractorStrategy,
}

impl SlurmJobTagger {
    pub fn new(strategy: JobCgroupRegexExtractorStrategy) -> Self {
        Self { strategy }
    }
}

impl JobTagger for SlurmJobTagger {
    fn attributes_for_cgroup(&mut self, cgroup: &Cgroup) -> Vec<(String, AttributeValue)> {
        // extracts attributes "job_id" and ("user" or "user_id") and maybe others like step or sub-step
        let extractor = match &self.strategy {
            JobCgroupRegexExtractorStrategy::SlurmAuto { v1, v2 } => match cgroup.hierarchy().version() {
                util_cgroups::CgroupVersion::V1 => v1,
                util_cgroups::CgroupVersion::V2 => v2,
            },
            JobCgroupRegexExtractorStrategy::Fixed(ex) => ex,
        };

        extractor
            .extract(cgroup.canonical_path())
            .expect("bad regex: it should only match if the input can be parsed into the specified types")
    }
}

pub fn extract_attr_string(key: &str, value: &AttributeValue) -> String {
    match value {
        AttributeValue::String(value) => value.clone(),
        _ => unreachable!("key {key} not found"),
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
pub enum JobIdentifier {
    /// Old-fashioned numerical job id.
    JobId(u64),
    /// New SLUID (Slurm 26.05+).
    Sluid(String),
}

impl Display for JobIdentifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobIdentifier::JobId(n) => n.fmt(f),
            JobIdentifier::Sluid(s) => s.fmt(f),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct JobAttrs {
    pub job_ident: Option<JobIdentifier>,
    pub step_id: Option<String>,
    pub substep_id: Option<String>,
    pub task_id: Option<String>,
}

impl JobAttrs {
    pub fn from(attrs: &[(String, AttributeValue)]) -> Self {
        let mut res = Self::default();
        for (k, v) in attrs {
            match k.as_str() {
                "job_id" => match v {
                    AttributeValue::U64(id) => res.job_ident = Some(JobIdentifier::JobId(*id)),
                    _ => unreachable!("job_id should be a u64, is the regex correct?"),
                },
                "job_sluid" => res.job_ident = Some(JobIdentifier::Sluid(extract_attr_string("job_sluid", v))),
                "step_id" => res.step_id = Some(extract_attr_string("step_id", v)),
                "substep_id" => res.substep_id = Some(extract_attr_string("substep_id", v)),
                "task_id" => res.task_id = Some(extract_attr_string("task_id", v)),
                _ => (),
            }
        }
        res
    }

    pub fn job_level(&self) -> Option<JobMonitoringLevel> {
        if self.job_ident.is_none() {
            return None;
        }

        let lvl = if self.task_id.is_some() {
            JobMonitoringLevel::Task
        } else if self.substep_id.is_some() {
            JobMonitoringLevel::SubStep
        } else if self.step_id.is_some() {
            JobMonitoringLevel::Step
        } else {
            JobMonitoringLevel::Job
        };
        Some(lvl)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::{
        attr::{
            JOB_REGEX_PSSLURM, JOB_REGEX_SLURM1, JOB_REGEX_SLURM2, JobAttrs, JobCgroupRegexExtractorStrategy,
            JobIdentifier, SlurmJobTagger,
        },
        config::JobMonitoringLevel,
    };
    use alumet::measurement::AttributeValue;
    use util_cgroups::{Cgroup, CgroupHierarchy, CgroupVersion};
    use util_cgroups_plugins::{job_annotation_transform::JobTagger, regex::RegexAttributesExtrator};

    #[test]
    fn job_attrs_no_job() {
        let attrs: Vec<(String, AttributeValue)> = vec![
            ("not_job_id".to_string(), AttributeValue::U64(15)),
            ("Glaedr".to_string(), AttributeValue::String("Oromis".to_string())),
        ];
        assert_eq!(JobAttrs::from(&attrs), JobAttrs::default());
    }

    #[test]
    fn job_attrs_old_job_id() {
        let attrs: Vec<(String, AttributeValue)> = vec![
            ("job_id".to_string(), AttributeValue::U64(19)),
            ("Saphira".to_string(), AttributeValue::String("Eragon".to_string())),
        ];
        assert_eq!(JobAttrs::from(&attrs).job_ident, Some(JobIdentifier::JobId(19)));
    }

    #[test]
    fn job_attrs_sluid() {
        let attrs: Vec<(String, AttributeValue)> = vec![
            ("job_sluid".to_string(), AttributeValue::String(String::from("s01AB"))),
            ("Saphira".to_string(), AttributeValue::String("Eragon".to_string())),
        ];
        assert_eq!(
            JobAttrs::from(&attrs).job_ident,
            Some(JobIdentifier::Sluid(String::from("s01AB")))
        );
    }

    #[test]
    fn tagger_slurm_cgroupv1() {
        let h = CgroupHierarchy::manually_unchecked_v1_named(PathBuf::from("/sys/fs/cgroup"), "test".to_string());

        let job_cgroup = Cgroup::from_cgroup_path(&h, "/slurm/uid_123/job_999".to_string());
        let mut tagger = SlurmJobTagger::new(JobCgroupRegexExtractorStrategy::Fixed(
            RegexAttributesExtrator::new(JOB_REGEX_SLURM1).unwrap(),
        ));
        assert_eq!(
            tagger.attributes_for_cgroup(&job_cgroup),
            vec![
                ("user_id".to_string(), AttributeValue::U64(123)),
                ("job_id".to_string(), AttributeValue::U64(999))
            ]
        );
    }

    #[test]
    fn tagger_slurm_cgroupv2() {
        let h = CgroupHierarchy::manually_unchecked(
            PathBuf::from("/sys/fs/cgroup"),
            CgroupVersion::V2,
            vec![String::from("cpuset")],
        );

        let job_cgroup = Cgroup::from_cgroup_path(&h, "/slurmstepd.scope/job_999".to_string());
        let mut tagger = SlurmJobTagger::new(JobCgroupRegexExtractorStrategy::Fixed(
            RegexAttributesExtrator::new(JOB_REGEX_SLURM2).unwrap(),
        ));
        assert_eq!(
            tagger.attributes_for_cgroup(&job_cgroup),
            vec![("job_id".to_string(), AttributeValue::U64(999))]
        );

        let task_cgroup =
            Cgroup::from_cgroup_path(&h, "/slurmstepd.scope/job_999/step_0/mysubthing/task_0".to_string());
        let mut tagger = SlurmJobTagger::new(JobCgroupRegexExtractorStrategy::Fixed(
            RegexAttributesExtrator::new(JOB_REGEX_SLURM2).unwrap(),
        ));
        assert_eq!(
            tagger.attributes_for_cgroup(&task_cgroup),
            vec![
                ("job_id".to_string(), AttributeValue::U64(999)),
                ("step_id".to_string(), AttributeValue::String(String::from("0"))),
                (
                    "substep_id".to_string(),
                    AttributeValue::String(String::from("mysubthing"))
                ),
                ("task_id".to_string(), AttributeValue::String(String::from("0"))),
            ]
        );
    }

    #[test]
    fn tagger_slurm_cgroupv2_sluid() {
        let h = CgroupHierarchy::manually_unchecked(
            PathBuf::from("/sys/fs/cgroup"),
            CgroupVersion::V2,
            vec![String::from("cpuset")],
        );

        let job_cgroup = Cgroup::from_cgroup_path(&h, "/slurmstepd.scope/sABC0F6".to_string());
        let mut tagger = SlurmJobTagger::new(JobCgroupRegexExtractorStrategy::Fixed(
            RegexAttributesExtrator::new(JOB_REGEX_SLURM2).unwrap(),
        ));
        assert_eq!(
            tagger.attributes_for_cgroup(&job_cgroup),
            vec![("job_sluid".to_string(), AttributeValue::String(String::from("sABC0F6")))]
        );

        let task_cgroup =
            Cgroup::from_cgroup_path(&h, "/slurmstepd.scope/sABC0F6/step_0/mysubthing/task_0".to_string());
        let mut tagger = SlurmJobTagger::new(JobCgroupRegexExtractorStrategy::Fixed(
            RegexAttributesExtrator::new(JOB_REGEX_SLURM2).unwrap(),
        ));
        assert_eq!(
            tagger.attributes_for_cgroup(&task_cgroup),
            vec![
                ("job_sluid".to_string(), AttributeValue::String(String::from("sABC0F6"))),
                ("step_id".to_string(), AttributeValue::String(String::from("0"))),
                (
                    "substep_id".to_string(),
                    AttributeValue::String(String::from("mysubthing"))
                ),
                ("task_id".to_string(), AttributeValue::String(String::from("0"))),
            ]
        );
    }

    #[test]
    fn tagger_psslurm_cgroupv2() {
        let h = CgroupHierarchy::manually_unchecked(
            PathBuf::from("/sys/fs/cgroup"),
            CgroupVersion::V2,
            vec![String::from("cpuset")],
        );

        let job_cgroup = Cgroup::from_cgroup_path(&h, "/slurm/user-guigui/job-2026".to_string());
        let mut tagger = SlurmJobTagger::new(JobCgroupRegexExtractorStrategy::Fixed(
            RegexAttributesExtrator::new(JOB_REGEX_PSSLURM).unwrap(),
        ));
        assert_eq!(
            tagger.attributes_for_cgroup(&job_cgroup),
            vec![
                ("user".to_string(), AttributeValue::String("guigui".to_string())),
                ("job_id".to_string(), AttributeValue::U64(2026))
            ]
        );

        let step_cgroup = Cgroup::from_cgroup_path(&h, "/slurm/user-guigui/job-2026/step-7".to_string());
        let mut tagger = SlurmJobTagger::new(JobCgroupRegexExtractorStrategy::Fixed(
            RegexAttributesExtrator::new(JOB_REGEX_PSSLURM).unwrap(),
        ));
        assert_eq!(
            tagger.attributes_for_cgroup(&step_cgroup),
            vec![
                ("user".to_string(), AttributeValue::String("guigui".to_string())),
                ("job_id".to_string(), AttributeValue::U64(2026)),
                ("step_id".to_string(), AttributeValue::String("7".to_string())),
            ]
        );

        let task_cgroup = Cgroup::from_cgroup_path(&h, "/slurm/user-guigui/job-2026/tasks".to_string());
        let mut tagger = SlurmJobTagger::new(JobCgroupRegexExtractorStrategy::Fixed(
            RegexAttributesExtrator::new(JOB_REGEX_PSSLURM).unwrap(),
        ));
        assert_eq!(
            tagger.attributes_for_cgroup(&task_cgroup),
            vec![
                ("user".to_string(), AttributeValue::String("guigui".to_string())),
                ("job_id".to_string(), AttributeValue::U64(2026)),
                ("task_id".to_string(), AttributeValue::String("tasks".to_string())),
            ]
        );
    }

    #[test]
    fn job_level_from_attrs() {
        let attrs = JobAttrs {
            job_ident: None,
            step_id: None,
            substep_id: None,
            task_id: None,
        };
        assert_eq!(attrs.job_level(), None);

        let attrs = JobAttrs {
            job_ident: Some(JobIdentifier::JobId(123)),
            step_id: None,
            substep_id: None,
            task_id: None,
        };
        assert_eq!(attrs.job_level(), Some(JobMonitoringLevel::Job));

        let attrs = JobAttrs {
            job_ident: Some(JobIdentifier::Sluid(String::from("sABCD999"))),
            step_id: None,
            substep_id: None,
            task_id: None,
        };
        assert_eq!(attrs.job_level(), Some(JobMonitoringLevel::Job));

        let attrs = JobAttrs {
            job_ident: Some(JobIdentifier::JobId(1)),
            step_id: Some(String::from("2")),
            substep_id: None,
            task_id: None,
        };
        assert_eq!(attrs.job_level(), Some(JobMonitoringLevel::Step));

        let attrs = JobAttrs {
            job_ident: Some(JobIdentifier::JobId(1)),
            step_id: Some(String::from("2")),
            substep_id: Some(String::from("3")),
            task_id: None,
        };
        assert_eq!(attrs.job_level(), Some(JobMonitoringLevel::SubStep));

        let attrs = JobAttrs {
            job_ident: Some(JobIdentifier::JobId(1)),
            step_id: Some(String::from("2")),
            substep_id: Some(String::from("3")),
            task_id: Some(String::from("4")),
        };
        assert_eq!(attrs.job_level(), Some(JobMonitoringLevel::Task));

        let attrs = JobAttrs {
            job_ident: Some(JobIdentifier::JobId(1)),
            step_id: None,
            substep_id: None,
            task_id: Some(String::from("tasks")),
        };
        assert_eq!(attrs.job_level(), Some(JobMonitoringLevel::Task));
    }
}
