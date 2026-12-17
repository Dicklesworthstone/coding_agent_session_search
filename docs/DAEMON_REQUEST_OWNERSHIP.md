# Model ownership during daemon inference

Foreground embedding and reranking requests acquire one shared model owner
before reading its ID/dimension or executing any inference chunk. The owner is
acquired in the model slot's lookup/publication handoff. There is no separate
warm-then-lookup window in which an unload can revoke a successful acquisition.

Every chunk and the response metadata use that same owner. Unloading the public
slot, or loading a replacement into it, affects subsequent requests rather than
mixing models within an admitted request. The old model is not republished. It
remains alive until the last borrower releases it; unload does not promise to
immediately return all model memory while inference still owns it.

Attested embedding checks that acquired producer against the connection identity
before inference, after each chunk, and before signing the complete response.
The dispatcher calls the producer's identity-bearing single or batch method,
as named by the challenge, and validates every returned binding. A foreign identity, wrong result count, malformed vector,
producer drift, deadline, shutdown, or later-chunk failure cannot produce a signed
successful prefix. The signing key, challenge, wire schema and protocol revision
are unchanged. This does not add a separate reranker identity protocol.

The socket client pins one candidate identity and its local authority while
`attestation_channel` still owns the connection. Discovery alone does not
authenticate the socket. If the verified embedder has not already obtained a
signed proof on this socket, the client sends a fresh random challenge before
any attested inference text. This covers both reranking as the first call and
reconnecting after a transport error. The proof and inference share one
deadline and socket lock. A replacement must prove the pinned identity,
including its generation. Start a new client to select another producer.
Before sending an attested call, the client checks the operation, input count
and ordered input digest against the challenge. A singleton batch remains
distinct from a single input. Reranking binds the query before the documents.
The client authenticates the reply while it owns the socket. A bad signature
closes that connection, and the verified fallback checks the proof again.

Unsigned results are confined to transient clients with no selected profile,
data directory or attestation channel. A pinned client rejects unsigned calls
before sending them, including calls already waiting for the socket when the
pin took effect. These checks cover daemon inference. They do not bind a
search index's corpus or individual shards to the daemon generation.

The existing input limits, chunk sizes, one-foreground-request admission,
shutdown checks and request deadline remain in force. No new worker, lock held
across native inference, retry loop, automatic download, or hash fallback is
introduced. Health/status continue observing short-lived publication snapshots;
they do not need the retained request owner. Running native code remains a
cooperative cancellation boundary, not forcibly preemptible execution.

## Regression coverage and qualification

`daemon::models::slot::acquisition_tests` covers concurrent single-flight owner
acquisition, unload waiting on loading, replacement and final-owner release,
and loader error/panic cleanup. `daemon::core::inference::ownership_tests` calls
the production request dispatcher and chunk planner, replacing or evicting the
published model during the first chunk. It checks complete output, later-request
selection, attestation/HMAC verification, binding refusals, later-chunk errors,
shutdown and owner release. Reranking also exercises the existing document-ID
score-order restoration.

The dispatcher fixtures use real hash-control vectors and synthetic reranker
scores with test-only registered routing labels. The client exchange tests
use Unix sockets and a signed fixture peer to exercise queued calls, the
first rerank, reconnects, producer drift and forged proofs. Native MiniLM
inference needs separate qualification with the pinned model assets.

Run the repository gate through DSR with remote compilation. Include
`daemon::client::`, `daemon::models::`, `daemon::core::inference::` and
`search::daemon_client::` in the library filters and run both
`daemon_client_integration` and `daemon_inference_wire`.
