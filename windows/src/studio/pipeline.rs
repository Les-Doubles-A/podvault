use crate::studio::jobs::{JobAbort, JobContext, JobExecutor};
use crate::studio::model::Job;

/// Exécuteur provisoire remplacé ensuite par le pipeline complet (écriture + voix + mixage).
pub struct PlaceholderPipelineExecutor;

impl JobExecutor for PlaceholderPipelineExecutor {
    fn execute(&self, _job: &Job, _ctx: &JobContext<'_>) -> Result<(), JobAbort> {
        Err(JobAbort::Failed(
            "Production pas encore branchée : les moteurs d'écriture et de voix seront reliés à l'étape suivante."
                .to_string(),
        ))
    }
}
