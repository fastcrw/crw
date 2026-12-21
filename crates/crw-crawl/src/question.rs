//! The `question` format's answer leg, shared by `scrape_url` (Phase 4) and the
//! upload path (`pdf::apply_llm_formats`) so neither keeps its own copy.

use crw_core::Deadline;
use crw_core::config::LlmConfig;
use crw_core::error::CrwResult;
use crw_core::types::{LlmUsage, ScrapeData, ScrapeRequest, validate_question};

/// The model config for the leg: the request deadline when there is one, else
/// none (the upload path has no request deadline, so `llm::chat` uses its fixed
/// per-attempt timeout, as the summary does there).
fn leg_config(llm: &LlmConfig, deadline: Option<Deadline>) -> LlmConfig {
    LlmConfig {
        deadline,
        ..llm.clone()
    }
}

/// Answer `req.question` from `data.markdown` into `data.answer`.
///
/// A failed model call is a warning, not an error: the scrape keeps whatever
/// else was asked and `answer` stays unset (a question-only request then fails
/// as no-content, refunded upstream). Only the request itself can be refused.
pub(crate) async fn run_question_leg(
    data: &mut ScrapeData,
    req: &ScrapeRequest,
    llm: &LlmConfig,
    deadline: Option<Deadline>,
) -> CrwResult<()> {
    validate_question(req)?;
    let question = req.question.as_deref().unwrap_or_default();
    let page = data.markdown.clone().unwrap_or_default();
    if page.trim().is_empty() {
        data.warnings
            .push("question: page has no text to answer from".into());
        return Ok(());
    }
    let llm = leg_config(llm, deadline);
    match crw_extract::question::answer_question(&page, question, &llm, req.max_content_chars).await
    {
        Ok(result) => {
            // The provider charged for the call whatever it returned.
            LlmUsage::accumulate(&mut data.llm_usage, result.usage);
            if result.content.trim().is_empty() {
                data.warnings.push("question failed: empty response".into());
            } else {
                data.answer = Some(result.content.trim().to_string());
                data.warnings.extend(result.warning);
            }
        }
        Err(e) => {
            // Lengths only: neither the question nor the answer is logged.
            tracing::warn!(
                question_chars = question.chars().count(),
                "question generation failed: {e}"
            );
            data.warnings.push(format!(
                "question failed: {}",
                crw_extract::question::failure_kind(&e)
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_deadline_leaves_the_config_deadline_unset() {
        let with = LlmConfig {
            deadline: Some(Deadline::from_request_ms(5_000)),
            ..Default::default()
        };
        assert!(leg_config(&with, None).deadline.is_none());
        assert!(
            leg_config(
                &LlmConfig::default(),
                Some(Deadline::from_request_ms(5_000))
            )
            .deadline
            .is_some()
        );
    }

    #[tokio::test]
    async fn an_empty_answer_still_records_the_usage_the_provider_charged() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "  "}}],
                "usage": {"prompt_tokens": 40, "completion_tokens": 2, "total_tokens": 42}
            })))
            .mount(&server)
            .await;
        let llm = LlmConfig {
            api_key: "k".into(),
            base_url: Some(format!("{}/v1", server.uri())),
            provider: "openai".into(),
            ..Default::default()
        };
        let req = ScrapeRequest {
            formats: vec![crw_core::types::OutputFormat::Question],
            question: Some("Q?".into()),
            ..Default::default()
        };
        let mut data = ScrapeData {
            markdown: Some("some page text".into()),
            ..Default::default()
        };
        run_question_leg(&mut data, &req, &llm, None).await.unwrap();
        assert!(data.answer.is_none());
        assert_eq!(
            data.warnings,
            vec!["question failed: empty response".to_string()]
        );
        let usage = data.llm_usage.expect("usage of a charged call is kept");
        assert_eq!(usage.total_tokens, 42);
    }

    #[tokio::test]
    async fn empty_markdown_makes_no_call_and_says_so() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let llm = LlmConfig {
            api_key: "k".into(),
            base_url: Some(server.uri()),
            provider: "openai".into(),
            ..Default::default()
        };
        let req = ScrapeRequest {
            formats: vec![crw_core::types::OutputFormat::Question],
            question: Some("Q?".into()),
            ..Default::default()
        };
        for md in [None, Some("  \n".to_string())] {
            let mut data = ScrapeData {
                markdown: md,
                ..Default::default()
            };
            run_question_leg(&mut data, &req, &llm, None).await.unwrap();
            assert!(data.answer.is_none());
            assert_eq!(
                data.warnings,
                vec!["question: page has no text to answer from".to_string()]
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
