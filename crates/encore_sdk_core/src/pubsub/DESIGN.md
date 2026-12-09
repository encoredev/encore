# Delivery sampling

Each delivery starts a new trace linked to the publisher context in
`encore_traceparent` and `encore_tracestate`. The message attribute
`encore_force_trace` forces head sampling when its value is exactly `true`.
Otherwise, a valid `encore_traceparent` supplies the sampled bit: `01` records
at local ratio zero; `00` drops at local ratio one. Other publisher flag bits
and tracestate stay in the link, not the new consumer context. Retries each
start a new trace.

Without the override or valid publisher context, the most specific configured
subscription/topic/default head rule applies. SDK publishing already writes
its publish span's context.

Provider delivery authentication and broker permissions define the trust
boundary. Topic-authorized publishers can set `encore_traceparent` or
`encore_force_trace`. There is no per-message Encore signature.

# Message bodies

A message's body is the bytes its SDK encoded (`MessageData::raw_body`):
JSON, protobuf, or the bytes of a raw topic. Every provider delivers them to
a subscriber byte for byte, so an SDK decodes them by the topic's type, and a
subscriber can take them as they are.

How a provider carries them is its own concern, undone before a subscriber
sees them. GCP carries bytes. NSQ's envelope carries a JSON body as JSON and
any other as base64, in `body_base64`. SNS takes only non-empty text, so a
body that is not text it takes is sent base64-encoded, with the attribute
`encore_body_encoding` saying so; the SQS subscriber decodes it and removes
the attribute (`sqs_sns/body.rs`). A body is decoded by its marker alone,
never by what it looks like.

Each SDK publishes a message with `encore_content_type`, its payload's media
type (`application/json`, `application/protobuf`, or
`application/octet-stream`), unless the publisher sets one. It is an ordinary
attribute, delivered to the handler, for a subscriber that takes the bytes to
know how to read them.
