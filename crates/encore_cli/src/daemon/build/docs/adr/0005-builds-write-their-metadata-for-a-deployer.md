# Builds write their metadata for a deployer

A deployer, such as Encore Cloud's platform, deploys a build without its source.
`encore build --metadata-out <dir>` gives it everything it needs from the build,
in one directory, written once the whole build has succeeded.

## What the directory holds

```text
meta                    the app metadata the build was made from (encore.parser.meta.v2.Data)
repo_info               its source information (encore.parser.meta.v2.RepoInfo)
build_info              what the build produced (encore.build.v1.BuildInfo)
migrations/<database>/  each database's migration files, as meta lists them
config_values           the values of the app's configs in each environment a
                        deployer deploys to (encore.build.v1.ConfigValues), when
                        it declares configs
```

- Each file is a binary protobuf message.
- `repo_info`'s paths under the app root are relative to it, since the reader
  has no source tree.
- Routes come from `meta`: every gateway records the routes it exposes and the
  service serving each. `build_info` only says which services each image runs,
  so the route tables for a set of images are the routes of their services.
- Migrations are files rather than contents inside `meta`, which the platform
  reads far more often than it runs migrations.
- Config values are resolved by the build, which has the config files, rather
  than shipped as files for a deployer to resolve with code of its own. The
  build doesn't know where it will be deployed, so it resolves every target a
  deployer can pick: each deployed environment type (development, preview,
  production), alone and with each `@<name>` overlay the files have. A target
  whose values are wrong holds the errors instead, and doesn't fail the build:
  an app may never deploy there. No value holds a secret field; the runtime
  fills those in.

## The layer graph

`build_info` describes the images as a graph rather than as lists of layers:
each service names its own layer, and each layer names the layers it requires
beneath it, down to a base image. Layers are keyed by digest, so a layer two
images share is one node. A base image is one node, keyed by its manifest's
digest, since a new image made from it needs its config too.

An image for any set of services is then each service's layer and every layer
it requires, stacked base first. That lets a deployer make an image with only
the services it deploys to a container, without building again.

Today each service's layers form a chain, the lowest requiring the base image
and the runtime layer. Layers several services share, such as per-language
runtimes or common dependencies, fit the same graph when the build makes them.

## Consequences

- The container spec (`/encore/container.pb`) lists the processes of one set of
  services, so an image for another set needs another. It is made per image,
  outside every service's graph. The direction is for the supervisor to
  assemble the spec at start from entries each layer carries, so composing an
  image becomes choosing layers.
- The layer graph comes from the daemonless builder, which reports each
  image's digest and layers: `--native`, or an image of several services. An
  image `docker buildx` built is listed with its services but neither, and its
  services are not in the graph. The rest of the directory does not depend on
  the builder, so a self-hoster building on a Mac, where only buildx can build
  Linux images of SDK apps, still gets it.
- `encore infra config generate` reads these directories.
