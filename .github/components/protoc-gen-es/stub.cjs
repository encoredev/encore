// Stands in for `typescript` and `@typescript/vfs`, which @bufbuild/protoplugin
// loads as it starts, to transpile the TypeScript of a plugin that generates
// nothing else. protoc-gen-es generates JavaScript and declarations itself and
// never asks it to, so the bundle goes without the 3.4 MB of TypeScript.
function unavailable() {
  throw new Error("protoc-gen-es was bundled without TypeScript, which it does not need");
}

module.exports = {
  createProgram: unavailable,
  createDefaultMapFromNodeModules: unavailable,
  createSystem: unavailable,
  createVirtualCompilerHost: unavailable,
};
