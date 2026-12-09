//! Encore semantic conventions: attribute keys (Encore's own and the stable
//! upstream ones Encore references), enum values, event names, and metric
//! names.
//!
//! Generated from `semconv/model/` by `semconv/weaver.sh generate`; do not
//! edit.

/// Attribute keys.
pub mod attr {
    /// Client address - domain name if available without reverse DNS lookup; otherwise, IP address or UNIX domain socket name.
    pub const CLIENT_ADDRESS: &str = "client.address";
    /// The port of whichever client was captured in `client.address`.
    pub const CLIENT_PORT: &str = "client.port";
    /// The caller's column.
    pub const CODE_COLUMN_NUMBER: &str = "code.column.number";
    /// The caller's source file.
    pub const CODE_FILE_PATH: &str = "code.file.path";
    /// The calling function's fully qualified name.
    pub const CODE_FUNCTION_NAME: &str = "code.function.name";
    /// The caller's line.
    pub const CODE_LINE_NUMBER: &str = "code.line.number";
    /// Real container ID shared by colocated processes, if available.
    pub const CONTAINER_ID: &str = "container.id";
    /// The name of a collection (table, container) within the database.
    pub const DB_COLLECTION_NAME: &str = "db.collection.name";
    /// The name of the database, fully qualified within the server address and port.
    pub const DB_NAMESPACE: &str = "db.namespace";
    /// The number of database operations included in a batch operation.
    pub const DB_OPERATION_BATCH_SIZE: &str = "db.operation.batch.size";
    /// The name of the operation or command being executed.
    pub const DB_OPERATION_NAME: &str = "db.operation.name";
    /// Low cardinality summary of a database query.
    pub const DB_QUERY_SUMMARY: &str = "db.query.summary";
    /// The database query being executed.
    pub const DB_QUERY_TEXT: &str = "db.query.text";
    /// Database response status code.
    pub const DB_RESPONSE_STATUS_CODE: &str = "db.response.status_code";
    /// The name of a stored procedure within the database.
    pub const DB_STORED_PROCEDURE_NAME: &str = "db.stored_procedure.name";
    /// The database management system (DBMS) product as identified by the client instrumentation.
    pub const DB_SYSTEM_NAME: &str = "db.system.name";
    /// Slug of the Encore environment.
    pub const DEPLOYMENT_ENVIRONMENT_NAME: &str = "deployment.environment.name";
    /// Description of the element targeted by a browser action.
    pub const ENCORE_BROWSER_ELEMENT: &str = "encore.browser.element";
    /// Key pressed in a browser action.
    pub const ENCORE_BROWSER_KEY: &str = "encore.browser.key";
    /// Entry kind in a system test's browser timeline.
    pub const ENCORE_BROWSER_KIND: &str = "encore.browser.kind";
    /// Browser node identifier for the targeted element, encoded as a string.
    pub const ENCORE_BROWSER_NODE: &str = "encore.browser.node";
    /// Local route that handled the browser's request.
    pub const ENCORE_BROWSER_ROUTE: &str = "encore.browser.route";
    /// Declared name of the bucket.
    pub const ENCORE_BUCKET_NAME: &str = "encore.bucket.name";
    /// Key of the object operated on; unset for list and multi-object delete.
    pub const ENCORE_BUCKET_OBJECT_KEY: &str = "encore.bucket.object.key";
    /// Bucket operation performed.
    pub const ENCORE_BUCKET_OPERATION: &str = "encore.bucket.operation";
    /// Infra provider implementing the bucket.
    pub const ENCORE_BUCKET_PROVIDER: &str = "encore.bucket.provider";
    /// Set to true on build output.
    pub const ENCORE_BUILD: &str = "encore.build";
    /// Declared name of the Redis database.
    pub const ENCORE_CACHE_DATABASE: &str = "encore.cache.database";
    /// Keys operated on, as the client sent them, with their database's prefix, in order. Keys often hold user data, so they are recorded only where the runtime config's `capture_cache_keys` says to: locally, by default.
    pub const ENCORE_CACHE_KEY: &str = "encore.cache.key";
    /// Cache operation performed.
    pub const ENCORE_CACHE_OPERATION: &str = "encore.cache.operation";
    /// Infra provider implementing the cache.
    pub const ENCORE_CACHE_PROVIDER: &str = "encore.cache.provider";
    /// Outcome of a cache operation.
    pub const ENCORE_CACHE_RESULT: &str = "encore.cache.result";
    /// What made a call the local daemon sent on a client's behalf.
    pub const ENCORE_CALL_CLIENT_KIND: &str = "encore.call.client.kind";
    /// The name of the client a call the local daemon sent was made for: an MCP client's own name, or the command that called.
    pub const ENCORE_CALL_CLIENT_NAME: &str = "encore.call.client.name";
    /// Declared name of the service a call between services is addressed to, on local propagation reports.
    pub const ENCORE_CALLEE: &str = "encore.callee";
    /// The caller a call between services names in its metadata (`x-encore-meta-caller`).
    pub const ENCORE_CALLER: &str = "encore.caller";
    /// Why a browser refuses the gateway's CORS answer to the request.
    pub const ENCORE_CORS_REFUSAL: &str = "encore.cors.refusal";
    /// The mode CPU time was spent in.
    pub const ENCORE_CPU_MODE: &str = "encore.cpu.mode";
    /// The JSON value of an opt-in traced Request Context field.
    pub const ENCORE_CTX: &str = "encore.ctx";
    /// How a database transaction ended.
    pub const ENCORE_DB_TRANSACTION_COMPLETION: &str = "encore.db.transaction.completion";
    /// Set when the transaction was abandoned without commit or rollback and rolled back.
    pub const ENCORE_DB_TRANSACTION_IMPLICIT_ROLLBACK: &str =
        "encore.db.transaction.implicit_rollback";
    /// ID of the deployment that started the process.
    pub const ENCORE_DEPLOY_ID: &str = "encore.deploy.id";
    /// Declared name of the endpoint handling or targeted by a request, independent of protocol.
    pub const ENCORE_ENDPOINT_NAME: &str = "encore.endpoint.name";
    /// Type of the environment the process runs in.
    pub const ENCORE_ENV_TYPE: &str = "encore.env.type";
    /// Logical API gateway selected, served, or relayed by this operation.
    pub const ENCORE_GATEWAY_NAME: &str = "encore.gateway.name";
    /// How many errors the response to a GraphQL request lists in its `errors`.
    pub const ENCORE_GRAPHQL_ERROR_COUNT: &str = "encore.graphql.error_count";
    /// The name of the GraphQL operation a request ran; absent for an anonymous one.
    pub const ENCORE_GRAPHQL_OPERATION_NAME: &str = "encore.graphql.operation.name";
    /// The type of the GraphQL operation a request ran.
    pub const ENCORE_GRAPHQL_OPERATION_TYPE: &str = "encore.graphql.operation.type";
    /// The gRPC status code a call ended with.
    pub const ENCORE_GRPC_STATUS_CODE: &str = "encore.grpc.status_code";
    /// Name of the middleware that ran the hook or answered the request.
    pub const ENCORE_MIDDLEWARE: &str = "encore.middleware";
    /// How the middleware hook failed.
    pub const ENCORE_MIDDLEWARE_FAILURE: &str = "encore.middleware.failure";
    /// Hook the middleware ran.
    pub const ENCORE_MIDDLEWARE_HOOK: &str = "encore.middleware.hook";
    /// Set to true on notices from the local runner.
    pub const ENCORE_NOTICE: &str = "encore.notice";
    /// How many times what an event reports happened since it was last reported, this time included.
    pub const ENCORE_OCCURRENCES: &str = "encore.occurrences";
    /// What a payload event carries.
    pub const ENCORE_PAYLOAD_KIND: &str = "encore.payload.kind";
    /// The zero-based position of the message in the original publish batch.
    pub const ENCORE_PAYLOAD_PUBSUB_BATCH_INDEX: &str = "encore.payload.pubsub.batch_index";
    /// Whether the payload was truncated to the capture size limit.
    pub const ENCORE_PAYLOAD_TRUNCATED: &str = "encore.payload.truncated";
    /// Why the payload event carries no content.
    pub const ENCORE_PAYLOAD_WITHHELD: &str = "encore.payload.withheld";
    /// Set when a process hosts every service instead of one.
    pub const ENCORE_PROCESS_MODE: &str = "encore.process.mode";
    /// Whether a call between services carried the context of the request it was made for, as the propagation check judged it.
    pub const ENCORE_PROPAGATION: &str = "encore.propagation";
    /// How many messages a batch publish was given.
    pub const ENCORE_PUBSUB_BATCH_MESSAGE_COUNT: &str = "encore.pubsub.batch.message_count";
    /// Delivery attempt of the message, starting at 1.
    pub const ENCORE_PUBSUB_DELIVERY_ATTEMPT: &str = "encore.pubsub.delivery_attempt";
    /// Provider-assigned message ID.
    pub const ENCORE_PUBSUB_MESSAGE_ID: &str = "encore.pubsub.message.id";
    /// Infra provider implementing the topic.
    pub const ENCORE_PUBSUB_PROVIDER: &str = "encore.pubsub.provider";
    /// Declared name of the subscription.
    pub const ENCORE_PUBSUB_SUBSCRIPTION: &str = "encore.pubsub.subscription";
    /// Declared name of the topic.
    pub const ENCORE_PUBSUB_TOPIC: &str = "encore.pubsub.topic";
    /// The protocol a request speaks over HTTP, where it is not plain HTTP.
    pub const ENCORE_REQUEST_PROTOCOL: &str = "encore.request.protocol";
    /// The original module or tracing target of an Encore diagnostic log.
    pub const ENCORE_RUNTIME_TARGET: &str = "encore.runtime.target";
    /// Output stream (`stdout` or `stderr`).
    pub const ENCORE_STREAM: &str = "encore.stream";
    /// Logical Encore service to which an operation is addressed.
    pub const ENCORE_TARGET_SERVICE_NAME: &str = "encore.target.service.name";
    /// ID of one run of a test case, on every span of what the test caused, whichever process recorded it: the value of the Request Context field `encore-test`, which travels with the test's calls and messages.
    pub const ENCORE_TEST_ID: &str = "encore.test.id";
    /// Name of the test case.
    pub const ENCORE_TEST_NAME: &str = "encore.test.name";
    /// Suite or package containing the test case.
    pub const ENCORE_TEST_SUITE: &str = "encore.test.suite";
    /// The Worker of its service the process runs; absent for the service's main process.
    pub const ENCORE_WORKER_NAME: &str = "encore.worker.name";
    /// Describes a class of error the operation ended with.
    pub const ERROR_TYPE: &str = "error.type";
    /// The exception's message.
    pub const EXCEPTION_MESSAGE: &str = "exception.message";
    /// The stack trace in the language's native format.
    pub const EXCEPTION_STACKTRACE: &str = "exception.stacktrace";
    /// The exception's type.
    pub const EXCEPTION_TYPE: &str = "exception.type";
    /// HTTP request method.
    pub const HTTP_REQUEST_METHOD: &str = "http.request.method";
    /// Original HTTP method sent by the client in the request line.
    pub const HTTP_REQUEST_METHOD_ORIGINAL: &str = "http.request.method_original";
    /// The ordinal number of request resending attempt (for any reason, including redirects).
    pub const HTTP_REQUEST_RESEND_COUNT: &str = "http.request.resend_count";
    /// [HTTP response status code](https://tools.ietf.org/html/rfc7231#section-6).
    pub const HTTP_RESPONSE_STATUS_CODE: &str = "http.response.status_code";
    /// The matched route template for the request. This MUST be low-cardinality and include all static path segments, with dynamic path segments represented with placeholders.
    pub const HTTP_ROUTE: &str = "http.route";
    /// Local socket address. Useful in case of a multi-IP host.
    pub const NETWORK_LOCAL_ADDRESS: &str = "network.local.address";
    /// Local socket port. Useful in case of a multi-port host.
    pub const NETWORK_LOCAL_PORT: &str = "network.local.port";
    /// Peer address of the network connection - IP address or UNIX domain socket name.
    pub const NETWORK_PEER_ADDRESS: &str = "network.peer.address";
    /// Peer port number of the network connection.
    pub const NETWORK_PEER_PORT: &str = "network.peer.port";
    /// [OSI application layer](https://wikipedia.org/wiki/Application_layer) or non-OSI equivalent.
    pub const NETWORK_PROTOCOL_NAME: &str = "network.protocol.name";
    /// The actual version of the protocol used for network communication.
    pub const NETWORK_PROTOCOL_VERSION: &str = "network.protocol.version";
    /// [OSI transport layer](https://wikipedia.org/wiki/Transport_layer) or [inter-process communication method](https://wikipedia.org/wiki/Inter-process_communication).
    pub const NETWORK_TRANSPORT: &str = "network.transport";
    /// Server domain name if available without reverse DNS lookup; otherwise, IP address or UNIX domain socket name.
    pub const SERVER_ADDRESS: &str = "server.address";
    /// Server port number.
    pub const SERVER_PORT: &str = "server.port";
    /// The string ID of the service instance.
    pub const SERVICE_INSTANCE_ID: &str = "service.instance.id";
    /// Logical name of the service.
    pub const SERVICE_NAME: &str = "service.name";
    /// Slug of the Encore application.
    pub const SERVICE_NAMESPACE: &str = "service.namespace";
    /// The version string of the service component. The format is not defined by these conventions.
    pub const SERVICE_VERSION: &str = "service.version";
    /// Absolute URL describing a network resource according to [RFC3986](https://www.rfc-editor.org/rfc/rfc3986)
    pub const URL_FULL: &str = "url.full";
    /// The [URI path](https://www.rfc-editor.org/rfc/rfc3986#section-3.3) component
    pub const URL_PATH: &str = "url.path";
    /// The [URI query](https://www.rfc-editor.org/rfc/rfc3986#section-3.4) component
    pub const URL_QUERY: &str = "url.query";
    /// The [URI scheme](https://www.rfc-editor.org/rfc/rfc3986#section-3.1) component identifying the used protocol.
    pub const URL_SCHEME: &str = "url.scheme";
    /// Value of the [HTTP User-Agent](https://www.rfc-editor.org/rfc/rfc9110.html#field.user-agent) header sent by the client.
    pub const USER_AGENT_ORIGINAL: &str = "user_agent.original";
}

/// Values of enum attributes, one module per attribute.
pub mod value {
    /// Values of [`super::attr::DB_SYSTEM_NAME`].
    pub mod db_system_name {
        pub const OTHER_SQL: &str = "other_sql";
        pub const SOFTWAREAG_ADABAS: &str = "softwareag.adabas";
        pub const ACTIAN_INGRES: &str = "actian.ingres";
        pub const AWS_DYNAMODB: &str = "aws.dynamodb";
        pub const AWS_REDSHIFT: &str = "aws.redshift";
        pub const AZURE_COSMOSDB: &str = "azure.cosmosdb";
        pub const INTERSYSTEMS_CACHE: &str = "intersystems.cache";
        pub const CASSANDRA: &str = "cassandra";
        pub const CLICKHOUSE: &str = "clickhouse";
        pub const COCKROACHDB: &str = "cockroachdb";
        pub const COUCHBASE: &str = "couchbase";
        pub const COUCHDB: &str = "couchdb";
        pub const DERBY: &str = "derby";
        pub const ELASTICSEARCH: &str = "elasticsearch";
        pub const FIREBIRDSQL: &str = "firebirdsql";
        pub const GCP_SPANNER: &str = "gcp.spanner";
        pub const GEODE: &str = "geode";
        pub const H2DATABASE: &str = "h2database";
        pub const HBASE: &str = "hbase";
        pub const HIVE: &str = "hive";
        pub const HSQLDB: &str = "hsqldb";
        pub const IBM_DB2: &str = "ibm.db2";
        pub const IBM_INFORMIX: &str = "ibm.informix";
        pub const IBM_NETEZZA: &str = "ibm.netezza";
        pub const INFLUXDB: &str = "influxdb";
        pub const INSTANTDB: &str = "instantdb";
        pub const MARIADB: &str = "mariadb";
        pub const MEMCACHED: &str = "memcached";
        pub const MONGODB: &str = "mongodb";
        pub const MICROSOFT_SQL_SERVER: &str = "microsoft.sql_server";
        pub const MYSQL: &str = "mysql";
        pub const NEO4J: &str = "neo4j";
        pub const OPENSEARCH: &str = "opensearch";
        pub const ORACLE_DB: &str = "oracle.db";
        pub const POSTGRESQL: &str = "postgresql";
        pub const REDIS: &str = "redis";
        pub const SAP_HANA: &str = "sap.hana";
        pub const SAP_MAXDB: &str = "sap.maxdb";
        pub const SQLITE: &str = "sqlite";
        pub const TERADATA: &str = "teradata";
        pub const TRINO: &str = "trino";
    }
    /// Values of [`super::attr::DEPLOYMENT_ENVIRONMENT_NAME`].
    pub mod deployment_environment_name {
        pub const PRODUCTION: &str = "production";
        pub const STAGING: &str = "staging";
        pub const TEST: &str = "test";
        pub const DEVELOPMENT: &str = "development";
    }
    /// Values of [`super::attr::ENCORE_BROWSER_KIND`].
    pub mod encore_browser_kind {
        pub const STEP: &str = "step";
        pub const ACTION: &str = "action";
        pub const REQUEST: &str = "request";
        pub const PROBLEM: &str = "problem";
    }
    /// Values of [`super::attr::ENCORE_BUCKET_OPERATION`].
    pub mod encore_bucket_operation {
        pub const UPLOAD: &str = "upload";
        pub const DOWNLOAD: &str = "download";
        pub const GET_ATTRS: &str = "get_attrs";
        pub const LIST: &str = "list";
        pub const DELETE: &str = "delete";
        pub const LIST_VERSIONS: &str = "list_versions";
        pub const UPDATE_ATTRS: &str = "update_attrs";
        pub const EXTEND_RETENTION: &str = "extend_retention";
    }
    /// Values of [`super::attr::ENCORE_BUCKET_PROVIDER`].
    pub mod encore_bucket_provider {
        pub const GCS: &str = "gcs";
        pub const S3: &str = "s3";
    }
    /// Values of [`super::attr::ENCORE_CACHE_PROVIDER`].
    pub mod encore_cache_provider {
        pub const REDIS: &str = "redis";
    }
    /// Values of [`super::attr::ENCORE_CACHE_RESULT`].
    pub mod encore_cache_result {
        pub const OK: &str = "ok";
        pub const MISS: &str = "miss";
        pub const CONFLICT: &str = "conflict";
        pub const ERROR: &str = "error";
    }
    /// Values of [`super::attr::ENCORE_CALL_CLIENT_KIND`].
    pub mod encore_call_client_kind {
        pub const DASHBOARD: &str = "dashboard";
        pub const MCP: &str = "mcp";
        pub const CLI: &str = "cli";
    }
    /// Values of [`super::attr::ENCORE_CPU_MODE`].
    pub mod encore_cpu_mode {
        pub const USER: &str = "user";
        pub const SYSTEM: &str = "system";
    }
    /// Values of [`super::attr::ENCORE_DB_TRANSACTION_COMPLETION`].
    pub mod encore_db_transaction_completion {
        pub const COMMIT: &str = "commit";
        pub const ROLLBACK: &str = "rollback";
    }
    /// Values of [`super::attr::ENCORE_ENV_TYPE`].
    pub mod encore_env_type {
        pub const DEVELOPMENT: &str = "development";
        pub const PRODUCTION: &str = "production";
        pub const EPHEMERAL: &str = "ephemeral";
        pub const TEST: &str = "test";
    }
    /// Values of [`super::attr::ENCORE_GRAPHQL_OPERATION_TYPE`].
    pub mod encore_graphql_operation_type {
        pub const QUERY: &str = "query";
        pub const MUTATION: &str = "mutation";
        pub const SUBSCRIPTION: &str = "subscription";
    }
    /// Values of [`super::attr::ENCORE_MIDDLEWARE_FAILURE`].
    pub mod encore_middleware_failure {
        pub const TIMEOUT: &str = "timeout";
        pub const OVERLOADED: &str = "overloaded";
        pub const ERROR: &str = "error";
        pub const PANIC: &str = "panic";
        pub const INVALID: &str = "invalid";
    }
    /// Values of [`super::attr::ENCORE_MIDDLEWARE_HOOK`].
    pub mod encore_middleware_hook {
        pub const REQUEST: &str = "request";
        pub const RESPONSE: &str = "response";
    }
    /// Values of [`super::attr::ENCORE_PAYLOAD_KIND`].
    pub mod encore_payload_kind {
        pub const PUBSUB_MESSAGE: &str = "pubsub.message";
        pub const REQUEST: &str = "request";
        pub const RESPONSE: &str = "response";
    }
    /// Values of [`super::attr::ENCORE_PAYLOAD_WITHHELD`].
    pub mod encore_payload_withheld {
        pub const COMPRESSED: &str = "compressed";
        pub const UNRECOGNIZED: &str = "unrecognized";
        pub const MALFORMED: &str = "malformed";
        pub const TOO_LARGE: &str = "too_large";
        pub const STREAMING: &str = "streaming";
    }
    /// Values of [`super::attr::ENCORE_PROCESS_MODE`].
    pub mod encore_process_mode {
        pub const TEST: &str = "test";
        pub const EXEC: &str = "exec";
    }
    /// Values of [`super::attr::ENCORE_PROPAGATION`].
    pub mod encore_propagation {
        pub const UNTRACED: &str = "untraced";
        pub const DETACHED: &str = "detached";
        pub const CONTEXT_DROPPED: &str = "context_dropped";
        pub const PROPAGATED: &str = "propagated";
    }
    /// Values of [`super::attr::ENCORE_PUBSUB_PROVIDER`].
    pub mod encore_pubsub_provider {
        pub const GCP_PUBSUB: &str = "gcp_pubsub";
        pub const AWS_SNS_SQS: &str = "aws_sns_sqs";
        pub const NSQ: &str = "nsq";
    }
    /// Values of [`super::attr::ENCORE_REQUEST_PROTOCOL`].
    pub mod encore_request_protocol {
        pub const GRPC: &str = "grpc";
        pub const GRAPHQL: &str = "graphql";
    }
    /// Values of [`super::attr::ERROR_TYPE`].
    pub mod error_type {
        pub const OTHER: &str = "_OTHER";
    }
    /// Values of [`super::attr::HTTP_REQUEST_METHOD`].
    pub mod http_request_method {
        pub const CONNECT: &str = "CONNECT";
        pub const DELETE: &str = "DELETE";
        pub const GET: &str = "GET";
        pub const HEAD: &str = "HEAD";
        pub const OPTIONS: &str = "OPTIONS";
        pub const PATCH: &str = "PATCH";
        pub const POST: &str = "POST";
        pub const PUT: &str = "PUT";
        pub const TRACE: &str = "TRACE";
        pub const QUERY: &str = "QUERY";
        pub const OTHER: &str = "_OTHER";
    }
    /// Values of [`super::attr::NETWORK_TRANSPORT`].
    pub mod network_transport {
        pub const TCP: &str = "tcp";
        pub const UDP: &str = "udp";
        pub const PIPE: &str = "pipe";
        pub const UNIX: &str = "unix";
        pub const QUIC: &str = "quic";
    }
}

/// Event names (`event.name` of log-based events).
pub mod event {
    pub const ENCORE_CLICKHOUSE_STATE: &str = "encore.clickhouse.state";
    pub const ENCORE_DATABASE_STATE: &str = "encore.database.state";
    pub const ENCORE_DIAGNOSTIC: &str = "encore.diagnostic";
    pub const ENCORE_GATEWAYS: &str = "encore.gateways";
    pub const ENCORE_INFRA_STATE: &str = "encore.infra.state";
    pub const ENCORE_OUTPUT: &str = "encore.output";
    pub const ENCORE_PAYLOAD: &str = "encore.payload";
    pub const ENCORE_POLICY: &str = "encore.policy";
    pub const ENCORE_PROBLEM: &str = "encore.problem";
    pub const ENCORE_PROBLEM_RESOLVED: &str = "encore.problem.resolved";
    pub const ENCORE_PROPAGATION_BROKEN: &str = "encore.propagation.broken";
    pub const ENCORE_RELOAD: &str = "encore.reload";
    pub const ENCORE_REQUEST_END: &str = "encore.request.end";
    pub const ENCORE_REQUEST_START: &str = "encore.request.start";
    pub const ENCORE_RUN_EXIT: &str = "encore.run.exit";
    pub const ENCORE_RUN_START: &str = "encore.run.start";
    pub const ENCORE_STALE: &str = "encore.stale";
    pub const ENCORE_UNIT_STATE: &str = "encore.unit.state";
}

/// Metric names (Encore's own and the stable upstream ones Encore imports).
pub mod metric {
    /// Duration of database client operations.
    pub const DB_CLIENT_OPERATION_DURATION: &str = "db.client.operation.duration";
    /// CPU time a process has used.
    pub const ENCORE_PROCESS_CPU_TIME: &str = "encore.process.cpu.time";
    /// The resident set size of a process.
    pub const ENCORE_PROCESS_MEMORY_USAGE: &str = "encore.process.memory.usage";
    /// Calls between services that did not carry their request's trace or Request Context.
    pub const ENCORE_PROPAGATION_BROKEN: &str = "encore.propagation.broken";
    /// Duration of HTTP server requests.
    pub const HTTP_SERVER_REQUEST_DURATION: &str = "http.server.request.duration";
}
