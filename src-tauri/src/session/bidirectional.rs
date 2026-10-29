#![forbid(unsafe_code)]

use super::{
    effective_language_pair, qwen_speaker_language_pair,
    runtime::{run_pipeline, InputKind, LanguagePair, OutputKind},
    SessionContext,
};

pub(super) async fn run(ctx: SessionContext) -> Result<(), anyhow::Error> {
    let (mic_source, mic_target) = effective_language_pair(ctx.req());
    let (speaker_source, speaker_target) = qwen_speaker_language_pair(ctx.req());
    ctx.status(format!(
        "双向翻译启动：麦克风通道 {mic_source} → {mic_target}，扬声器通道 {speaker_source} → {speaker_target}",
    ))
    .await;

    let mic_pair = LanguagePair::new(mic_source, mic_target);
    let speaker_pair = LanguagePair::new(speaker_source, speaker_target);

    let mic_ctx = ctx.clone();
    let speaker_ctx = ctx;
    let mic_future = run_pipeline(
        mic_ctx,
        "双向-麦克风",
        InputKind::PhysicalMicrophone,
        OutputKind::VirtualMicrophone,
        mic_pair,
    );
    let speaker_future = run_pipeline(
        speaker_ctx,
        "双向-扬声器",
        InputKind::VirtualSpeaker,
        OutputKind::PhysicalSpeaker,
        speaker_pair,
    );
    // 用户停止立即中断两路播放；两条连接各自完成有界收尾并接收最终文字。
    let (first_result, second_result) = tokio::join!(mic_future, speaker_future);

    combine_results(first_result, second_result)
}

/// Combine the two pipeline results. `run_pipeline` already maps a
/// cancellation-induced teardown to `Ok(())`, so any `Err` here is a genuine
/// failure; when both channels fail, aggregate both messages instead of
/// silently discarding the second.
fn combine_results(
    first: Result<(), anyhow::Error>,
    second: Result<(), anyhow::Error>,
) -> Result<(), anyhow::Error> {
    match (first, second) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), Ok(())) => Err(err),
        (Ok(()), Err(err)) => Err(err),
        (Err(first), Err(second)) => Err(anyhow::anyhow!("{first}; {second}")),
    }
}

#[cfg(test)]
mod tests {
    use super::combine_results;

    #[test]
    fn both_ok_is_ok() {
        assert!(combine_results(Ok(()), Ok(())).is_ok());
    }

    #[test]
    fn single_error_is_propagated() {
        let first = combine_results(Err(anyhow::anyhow!("mic boom")), Ok(()));
        assert_eq!(first.unwrap_err().to_string(), "mic boom");
        let second = combine_results(Ok(()), Err(anyhow::anyhow!("speaker boom")));
        assert_eq!(second.unwrap_err().to_string(), "speaker boom");
    }

    #[test]
    fn both_errors_are_aggregated_not_dropped() {
        let combined = combine_results(
            Err(anyhow::anyhow!("mic boom")),
            Err(anyhow::anyhow!("speaker boom")),
        );
        let msg = combined.unwrap_err().to_string();
        assert!(msg.contains("mic boom"), "first error lost: {msg}");
        assert!(msg.contains("speaker boom"), "second error lost: {msg}");
    }
}
