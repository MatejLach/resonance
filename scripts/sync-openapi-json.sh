#!/usr/bin/env bash
set -euo pipefail

# Regenerate canonical OpenAPI 3.1 JSON mirrors from the YAML sources so
# docs/api/openapi.{yaml,json} and docs/api/bridge-openapi.{yaml,json}
# always stay semantically identical.
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

ruby -ryaml -rjson -e '
def rewrite_refs(obj)
  case obj
  when Hash
    obj.transform_values do |v|
      if v.is_a?(String) && v.start_with?("./openapi.yaml#/")
        v.sub("./openapi.yaml#/", "./openapi.json#/")
      else
        rewrite_refs(v)
      end
    end
  when Array
    obj.map { |v| rewrite_refs(v) }
  else
    obj
  end
end

[
  ["docs/api/openapi.yaml", "docs/api/openapi.json"],
  ["docs/api/bridge-openapi.yaml", "docs/api/bridge-openapi.json"]
].each do |src, dst|
  doc = rewrite_refs(YAML.load_file(src))
  File.write(dst, JSON.pretty_generate(doc) + "\n")
  puts "Synced #{dst} <- #{src} (#{doc["paths"].size} paths, #{doc["components"]["schemas"].size} schemas)"
end
'
