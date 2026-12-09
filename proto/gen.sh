#!/usr/bin/env bash

set -e -x

GO_OPT=paths=source_relative

protoc -I . --go_out=. --go_opt=$GO_OPT \
  ./encore/parser/schema/v1/schema.proto
