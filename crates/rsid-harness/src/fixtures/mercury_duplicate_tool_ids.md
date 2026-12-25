# Mercury duplicate-ID replay (#6028)

This is a reconstruction, **not a raw live capture**. The reported session's
persisted tool results both used `web_search` as their ID. No raw stream was
available, and the authorized live probe could not run because the sandbox and
readable daemon environment did not expose `INCEPTION_API_KEY`.

The fixture follows Inception's documented OpenAI-compatible
[`ToolCallDelta`](https://docs.inceptionlabs.ai/api-reference/chat/create-a-chat-completion):
the call's `index` selects its accumulator, `id`/`type` appear in its first
chunk, later IDs may be null, and `function.arguments` arrives incrementally.
The split function names exercise the existing Mercury `merge_tool_name`
handling in `sse.rs` (#2253). The duplicate `web_search` IDs reconstruct the
observed failure; their exact original wire representation remains unconfirmed.

The loop test replays two calls, their results, a second tool turn and the final
follow-up. It checks uniqueness across turns, result/event correspondence,
Chat Completions request JSON, and preservation through history normalization.
On `origin/rolling` at `ed2152f635bc8a7119ff52444d63d89296bdf80c`, the
regression fails with four results sharing one ID (`one result per call`,
actual 4, expected 1). A post-deploy live session remains required to confirm
Mercury's actual ID bytes and end-to-end behavior.
