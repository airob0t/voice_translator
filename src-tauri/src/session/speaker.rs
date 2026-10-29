#![forbid(unsafe_code)]

use super::{
    qwen_speaker_language_pair,
    runtime::{run_pipeline, InputKind, LanguagePair, OutputKind},
    SessionContext,
};

pub(super) async fn run(ctx: SessionContext) -> Result<(), anyhow::Error> {
    let (source, target) = qwen_speaker_language_pair(ctx.req());
    run_pipeline(
        ctx,
        "单扬声器",
        InputKind::VirtualSpeaker,
        OutputKind::PhysicalSpeaker,
        LanguagePair::new(source, target),
    )
    .await
}
