#![forbid(unsafe_code)]

use super::{
    effective_language_pair,
    runtime::{run_pipeline, InputKind, LanguagePair, OutputKind},
    SessionContext,
};

pub(super) async fn run(ctx: SessionContext) -> Result<(), anyhow::Error> {
    let (source, target) = effective_language_pair(ctx.req());
    run_pipeline(
        ctx,
        "本机外语译母语",
        InputKind::PhysicalMicrophone,
        OutputKind::PhysicalSpeaker,
        LanguagePair::new(source, target),
    )
    .await
}
