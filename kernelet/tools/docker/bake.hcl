# SPDX-License-Identifier: MPL-2.0
variable "BASE_VERSION" {}
variable "IMAGE_TAG" { default = "kernelet-dev" }

target "dependencies" {
  target = "dependencies"
  platforms = ["linux/amd64"]
}
target "deepseek" {
  inherits = ["dependencies"]
  context = "kernelet/examples/deepseek-harness"
}
target "openclaw" {
  inherits = ["dependencies"]
  context = "kernelet/examples/openclaw"
}
target "codex" {
  inherits = ["dependencies"]
  context = "kernelet/examples/codex"
}
target "redis" {
  inherits = ["dependencies"]
  context = "kernelet/examples/redis"
}
target "sqlite" {
  dockerfile = "Dockerfile.next"
  inherits = ["dependencies"]
  context = "kernelet/examples/sqlite"
}
target "default" {
  context = "."
  dockerfile = "kernelet/tools/docker/Dockerfile"
  args = { BASE_VERSION = BASE_VERSION }
  tags = [IMAGE_TAG]
  platforms = ["linux/amd64"]
  contexts = {
    deepseek-deps = "target:deepseek"
    openclaw-deps = "target:openclaw"
    codex-deps = "target:codex"
    redis-deps = "target:redis"
    sqlite-deps = "target:sqlite"
  }
}
