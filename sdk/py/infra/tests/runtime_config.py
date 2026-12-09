"""Minimal real runtime configuration for SDK tests."""

from __future__ import annotations

import base64
from dataclasses import dataclass, field


@dataclass
class ClickHouseDatabase:
    """A ClickHouse database in the runtime config, and its users by level."""

    encore_name: str
    cloud_name: str
    #: (username, password) of the read, write and admin users, where set.
    read: tuple[str, str] | None = None
    write: tuple[str, str] | None = None
    admin: tuple[str, str] | None = None
    service_roles: dict[str, str] = field(default_factory=dict)


@dataclass
class ClickHouse:
    """A ClickHouse server, by its HTTP URL, and its databases."""

    url: str
    databases: list[ClickHouseDatabase]


def runtime_config(
    *,
    redis_host: str | None = None,
    redis_databases: tuple[str, ...] = ("wire",),
    postgres_host: str | None = None,
    services: dict[str, str] | None = None,
    configs: list[tuple[str, list[str], str, str]] | None = None,
    config_file: str | None = None,
    clickhouse: ClickHouse | None = None,
) -> str:
    """A serialized RuntimeConfig proto, base64-encoded as the runtime expects.

    Hand-encoded rather than built with a protobuf library: the Python SDK has no
    protobuf dependency, and the handful of fields needed here are small enough to
    emit directly.
    """

    def tag(field: int, wire: int) -> bytes:
        return _varint((field << 3) | wire)

    def _varint(n: int) -> bytes:
        out = bytearray()
        while True:
            b = n & 0x7F
            n >>= 7
            out.append(b | (0x80 if n else 0))
            if not n:
                return bytes(out)

    def s(field: int, value: str) -> bytes:
        raw = value.encode()
        return tag(field, 2) + _varint(len(raw)) + raw

    def msg(field: int, body: bytes) -> bytes:
        return tag(field, 2) + _varint(len(body)) + body

    def enum(field: int, value: int) -> bytes:
        return tag(field, 0) + _varint(value)

    # Environment{app_id=1, app_slug=2, env_id=3, env_name=4, env_type=5, cloud=6}
    environment = (
        s(1, "app-id-opaque")
        + s(2, "my-app")
        + s(3, "env-1")
        + s(4, "staging")
        + enum(5, 1)  # TYPE_DEVELOPMENT
        + enum(6, 4)  # CLOUD_GCP
    )
    # Gateway{rid=1, encore_name=2, origins=7}
    api = s(1, "gw:api") + s(2, "api") + s(7, "https://api.example.com") + s(7, "*")
    admin = s(1, "gw:admin") + s(2, "admin") + s(7, "https://admin.example.com")
    # Frontend{rid=1, encore_name=2, origins=3}
    web = s(1, "fe:web") + s(2, "web") + s(3, "https://example.com")
    # Infrastructure.Resources{gateways=1, redis_clusters=4, frontends=11};
    # Infrastructure{resources=1}
    resources = msg(1, api) + msg(1, admin) + msg(11, web)
    credentials = b""
    if redis_host is not None:
        server = s(1, "redis:server") + s(2, redis_host) + enum(3, 1)
        pool = s(2, "redis:role") + enum(4, 4)
        cluster = s(1, "redis:cluster") + msg(2, server)
        for name in redis_databases:
            database = s(1, f"redis:db:{name}") + s(2, name) + s(4, f"{name}/")
            cluster += msg(3, database + msg(5, pool))
        resources += msg(4, cluster)
        credentials = msg(3, s(1, "redis:role"))
    if postgres_host is not None:
        server = s(1, "sql:server") + s(2, postgres_host) + enum(3, 1)
        pool = s(2, "sql:role") + enum(4, 2)
        database = (
            s(1, "sql:db") + s(2, "postgres-tests") + s(3, "postgres") + msg(4, pool)
        )
        cluster = s(1, "sql:cluster") + msg(2, server) + msg(3, database)
        role = s(1, "sql:role") + s(2, "postgres") + msg(3, s(1, "encore-test"))
        resources += msg(2, cluster)
        credentials += msg(2, role)
    if clickhouse is not None:
        # ClickHouseServer{rid=1, url=2, kind=3}; ClickHouseCluster{rid=1,
        # servers=2, databases=3}; ClickHouseDatabase{rid=1, encore_name=2,
        # cloud_name=3, read_user_rid=4, write_user_rid=5, admin_user_rid=6,
        # max_connections=7, service_roles=8};
        # Infrastructure.Resources.clickhouse_clusters=13.
        server = s(1, "ch:server") + s(2, clickhouse.url) + enum(3, 1)
        cluster = s(1, "ch:cluster") + msg(2, server)
        users: dict[tuple[str, str], str] = {}
        for db in clickhouse.databases:
            body = s(1, f"ch:db:{db.encore_name}") + s(2, db.encore_name)
            body += s(3, db.cloud_name)
            for number, user in ((4, db.read), (5, db.write), (6, db.admin)):
                if user is not None:
                    rid = users.setdefault(user, f"ch:user:{len(users)}")
                    body += s(number, rid)
            for svc, role in db.service_roles.items():
                body += msg(8, s(1, svc) + s(2, role))
            cluster += msg(3, body)
        resources += msg(13, cluster)
        # ClickHouseUser{rid=1, username=2, password=3 (SecretData{embedded=1})};
        # Infrastructure.Credentials.clickhouse_users=4.
        for (username, password), rid in users.items():
            credentials += msg(4, s(1, rid) + s(2, username) + msg(3, s(1, password)))
    # AppConfig{rid=1, encore_name=2, services=3, json_schema=4, value=5}, as
    # (name, services, schema, value); Infrastructure.Resources.app_configs=9.
    for name, given_to, schema, value in configs or ():
        body = s(1, f"config:{name}") + s(2, name)
        for svc in given_to:
            body += s(3, svc)
        resources += msg(9, body + s(4, schema) + s(5, value))
    # ConfigSource{file=1}; Infrastructure.Resources.config_source=10.
    if config_file is not None:
        resources += msg(10, s(1, config_file))
    infra = msg(1, resources) + msg(2, credentials)
    # Deployment{deploy_id=1, hosted_services=5, revision=11}
    # HostedService.routes: GET /private/{id} redacts its id in telemetry.
    endpoint = s(1, "private") + msg(3, s(6, "id") + s(3, "user-agent") + s(5, "token"))
    route = s(1, "/private/{id}") + s(2, "GET") + msg(3, endpoint)
    ordinary = s(1, "/orders/{id}") + s(2, "GET") + msg(3, s(1, "orders"))
    # Protobuf field 1 is sensitive in either unary direction.
    rules = msg(1, msg(1, msg(1, b"\x08\x01\x10\x01")))
    grpc_endpoint = s(1, "run") + msg(3, msg(1, rules) + msg(2, rules))
    grpc_route = s(1, "/probe.Check/Run") + s(2, "POST") + msg(3, grpc_endpoint)
    hosted = s(1, "orders") + msg(4, route) + msg(4, ordinary) + msg(4, grpc_route)
    deployment = s(1, "deploy-1") + msg(5, hosted) + s(11, "abc123")
    if services is not None:
        discovery = b"".join(
            msg(1, s(1, name) + msg(2, s(1, url))) for name, url in services.items()
        )
        deployment += msg(8, discovery)

    # RuntimeConfig{environment=1, infra=2, deployment=3}
    cfg = msg(1, environment) + msg(2, infra) + msg(3, deployment)
    return base64.b64encode(cfg).decode()
