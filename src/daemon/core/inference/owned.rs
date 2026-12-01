//! Attestation checks the identity-bearing responses of the acquired producer.
//! A stable public slot before/after inference does not bind intermediate chunks.

use super::*;

pub(super) fn attested_batch(
    producer: &dyn Embedder,
    state: &DaemonAttestationState,
    operation: DaemonOperationV1,
    texts: &[&str],
    budget: &Budget<'_>,
) -> Result<Vec<Vec<f32>>, ErrorResponse> {
    budget.check()?;
    verify_live_identity(producer, state)?;
    // Honor producer overrides. Never infer raw vectors and then attach the
    // connection's expected identity to them at this boundary.
    let admit = |embedding: frankensearch::core::IdentityBoundEmbedding| {
        budget.check()?;
        embedding.validate().map_err(|_| {
            error(
                ErrorCode::Internal,
                "native embedder returned an invalid bound embedding",
                false,
            )
        })?;
        if embedding.identity != state.connection.embedding_identity {
            return Err(error(
                ErrorCode::ModelLoadFailed,
                "embedding response does not match the request's attested producer",
                false,
            ));
        }
        Ok(embedding.values)
    };
    let inference_failed = |_| {
        error(
            ErrorCode::Internal,
            "native embedding inference failed",
            false,
        )
    };
    let infer_one = |text: &str| {
        budget.check()?;
        verify_live_identity(producer, state)?;
        let outcome = producer.embed_bound_sync(text);
        budget.check()?;
        verify_live_identity(producer, state)?;
        admit(outcome.map_err(inference_failed)?)
    };
    match operation {
        DaemonOperationV1::Embed if texts.len() == 1 => Ok(vec![infer_one(texts[0])?]),
        // A bound-single override may differ from the default batch, which
        // calls raw inference. Admit each result before starting the next.
        DaemonOperationV1::EmbedBatch if !producer.bound_batch_is_native() => {
            texts.iter().map(|text| infer_one(text)).collect()
        }
        DaemonOperationV1::EmbedBatch => {
            let outcome = producer.embed_batch_bound_sync(texts);
            budget.check()?;
            verify_live_identity(producer, state)?;
            let embeddings = outcome.map_err(inference_failed)?;
            if embeddings.len() != texts.len() {
                return Err(error(
                    ErrorCode::Internal,
                    "native embedder returned the wrong batch length",
                    false,
                ));
            }
            embeddings.into_iter().map(admit).collect()
        }
        _ => Err(error(
            ErrorCode::InvalidInput,
            "invalid attested embedding operation",
            false,
        )),
    }
}
