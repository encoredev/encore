//! What the parser makes of each fixture app: its services, routes and
//! resources, and what each service does with them. This is the metadata the
//! platform deploys from, so a change here changes what a deploy creates.

use encore_smoke_tests::meta;

meta!(go_api_framework, "go/api-framework");
meta!(go_gateway, "go/gateway");
meta!(go_hello_world, "go/hello-world");

meta!(ts_api_framework, "ts/api-framework");
meta!(ts_express_hello_world, "ts/express-hello-world");
meta!(ts_gateway, "conformance/gateway/ts");

meta!(py_django_hello_world, "py/django-hello-world");
meta!(py_fastapi_hello_world, "py/fastapi-hello-world");
meta!(py_gateway, "py/gateway");
meta!(py_reqctx_propagation, "py/reqctx-propagation");

meta!(rs_axum_hello_world, "rs/axum-hello-world");
meta!(rs_gateway, "conformance/gateway/rs");

meta!(multi_service_example, "multi/multi-service-example");
meta!(multi_request_editor, "multi/request-editor");

meta!(conformance_basics_go, "conformance/basics/go");
meta!(conformance_basics_ts, "conformance/basics/ts");
meta!(conformance_basics_py, "conformance/basics/py");
meta!(conformance_basics_rs, "conformance/basics/rs");
meta!(conformance_gateway_go, "conformance/gateway/go");
meta!(conformance_gateway_py, "conformance/gateway/py");
meta!(conformance_storage_go, "conformance/storage/go");
meta!(conformance_storage_ts, "conformance/storage/ts");
meta!(conformance_storage_py, "conformance/storage/py");
meta!(conformance_storage_rs, "conformance/storage/rs");
meta!(conformance_pubsub_go, "conformance/pubsub/go");
meta!(conformance_pubsub_ts, "conformance/pubsub/ts");
meta!(conformance_pubsub_py, "conformance/pubsub/py");
meta!(conformance_pubsub_rs, "conformance/pubsub/rs");
meta!(conformance_config_go, "conformance/config/go");
meta!(conformance_config_ts, "conformance/config/ts");
meta!(conformance_config_py, "conformance/config/py");
meta!(conformance_config_rs, "conformance/config/rs");
meta!(conformance_cron_go, "conformance/cron/go");
meta!(conformance_cron_ts, "conformance/cron/ts");
meta!(conformance_cron_py, "conformance/cron/py");
meta!(conformance_cron_rs, "conformance/cron/rs");
meta!(conformance_layout_go, "conformance/layout/go");
meta!(conformance_layout_ts, "conformance/layout/ts");
meta!(conformance_layout_py, "conformance/layout/py");
meta!(conformance_layout_rs, "conformance/layout/rs");
