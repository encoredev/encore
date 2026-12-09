# Django hello world

A conventional Django project with `manage.py`, the development server, standard
middleware and admin. Encore provisions PostgreSQL and an object-storage bucket.
Django uses the standard PostgreSQL backend and psycopg to connect through the
Encore runtime’s database proxy.

Views are synchronous and use `asgiref.sync.async_to_sync` to call Encore's async
storage API. Django’s ORM, auth, admin, and sessions all use the Encore-managed
PostgreSQL database. The `Note` model demonstrates normal ORM queries.

Encore's WSGI middleware traces requests on Django's development server.
Object downloads wrap the bucket call in an `encore.tracing.span` and use
`encore.logs` to write the `reading object` record under that span.
`encore trace list` and `encore trace get <id>` show the spans. Django ORM
queries use psycopg directly, so the Encore SDK does not trace them.

## Run

Build the local native SDK from the repository root:

```sh
cargo xtask build-py-runtime
```

Then run `encore run` from this directory (or use your local `encore-alpha`
wrapper). Configure `ENCORE_RUNTIMES_PATH` to point to the repository's `runtimes`
directory when using a development CLI. The checked-in uv lockfile selects uv
for dependency management. The SDK comes from `../../../sdk/py/infra`.

`main.py` is a small adapter that runs Django's `runserver` on
`ENCORE_LISTEN_ADDR`. It disables Django's reloader because Encore restarts the
service on changes. Django's normal startup checks import the views and initialize
the Encore SDK before serving requests.

Use Django management commands through Encore so the SDK receives its runtime
configuration:

```sh
encore exec -- uv run python manage.py migrate
encore exec -- uv run python manage.py createsuperuser
```

After migrations, Django’s admin is available at `/admin/` and the ORM example at
`/notes/`. Object-storage endpoints do not require database migrations. `runserver` and the example settings are for
local development, not production.

## Type checking

From this directory:

```sh
uv sync --locked
uv run --locked pyright
```

The dev dependencies include `django-stubs` so Pyright can understand Django's
model fields, forms, and test client. Select this example's `.venv/bin/python`
in your editor as well.

## Database integration

`storage/resources.py` declares `postgres.Database("django")` without an Encore
SQL migration directory. `config/settings.py` points Django at it with
`encore.django.database(db.admin())`: Django’s PostgreSQL backend, connecting
through Encore’s proxy, with the admin access migrations need. It finds the
database when it connects, so under `encore test` each test reaches its own.

Django owns the schema, including auth and session tables. Encore provisions the
database but does not run Django migrations automatically. After model changes:

```sh
encore exec -- uv run python manage.py makemigrations
encore exec -- uv run python manage.py migrate
```

Commit generated Django migrations. Apply them before serving ORM endpoints.
Under `encore test`, `tests/test_orm.py` migrates once, in a `testing.Fixture`,
and each test starts from a copy of the migrated database.

## Try it

Set `BASE_URL` to the service URL printed by Encore:

```sh
curl "$BASE_URL/"
curl -X POST "$BASE_URL/notes/" -d 'title=Hello from the Django ORM'
curl "$BASE_URL/notes/1/" # Replace 1 with the ID returned when creating the note.
curl "$BASE_URL/notes/"
curl -X PUT "$BASE_URL/objects/hello.txt" -H 'Content-Type: text/plain' --data-binary 'Hello!'
curl "$BASE_URL/objects/hello.txt"
curl "$BASE_URL/objects/?prefix=hello"
curl -X PUT "$BASE_URL/objects/hello.txt?if_not_exists=true" --data-binary 'Replacement'
curl -X DELETE "$BASE_URL/objects/hello.txt"
```

Creating a note returns 201 with its `id` and `title`. Getting a note by ID returns
the same fields, or 404 if it does not exist. An invalid title returns 400.

The conditional upload returns 412 if the object exists. Missing downloads return
404. Listing returns at most 100 objects. The storage API demo has no authentication and explicitly exempts its write
endpoints from CSRF checks. Django's normal CSRF middleware remains enabled for
other views, including the admin.

## Structure

- `config/` — Django settings, URL configuration, and standard ASGI/WSGI applications.
- `storage/resources.py` — database and bucket declarations discovered by Encore.
- `storage/views.py` — object-storage and ORM views.
- `storage/models.py`, `forms.py`, `admin.py`, `migrations/` — standard Django model integration.
- `main.py` — adapter from Encore to Django’s development server.
- `config/wsgi.py` — Django application wrapped in Encore’s WSGI middleware.
- `tests/` — real storage integration tests through Django's standard test client.

Run `encore test` from this directory to exercise the endpoints with isolated storage.
