"""Request Context and distributed tracing for HTTP servers.

``encore.run(app)`` serves an ASGI application using Encore's built-in HTTP/1.1
and HTTP/2 server (powered by Rust's ``hyper``), automatically attaching
Request Context fields (see ``encore.reqctx``) and a request span to each
incoming request.

If you run your application with a separate server (such as Uvicorn or
Gunicorn), add Encore's middleware instead: ``encore.server.asgi.Middleware``
or ``encore.server.wsgi.Middleware``.
"""
