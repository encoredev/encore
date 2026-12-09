// What @bufbuild/protoc-gen-es's bin/protoc-gen-es runs.
const { runNodeJs } = require("@bufbuild/protoplugin");
const { protocGenEs } = require("@bufbuild/protoc-gen-es/dist/cjs/src/protoc-gen-es-plugin.js");

runNodeJs(protocGenEs);
