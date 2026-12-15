#!/bin/sh
# The editable config lives in the data volume, so the dashboard's Config view
# can save it and the edits survive a new container. Its template is
# /etc/apexsim/server.toml: the image's, or the one scripts/deploy_server.ps1
# renders and mounts over it. /data/.server.toml.template remembers the
# template the copy was made from:
# - the same template as at the last start: the copy, with any dashboard
#   edits, stays;
# - a new template (a deploy changed the auth mode or the tokens, or a new
#   image changed the defaults), or no record of one: the copy is made again,
#   and the previous one, when it differs, is kept as /data/server.toml.bak.
# The copies hold the tokens, so only the server's user may read them.
set -e
template=/etc/apexsim/server.toml
config=/data/server.toml
seeded=/data/.server.toml.template
if [ ! -f "$config" ] || ! cmp -s "$template" "$seeded"; then
  (
    umask 077
    if [ -f "$config" ] && ! cmp -s "$template" "$config"; then
      cp "$config" "$config.bak"
      echo "docker-entrypoint: $template changed: $config made again from it, the previous one kept as $config.bak" >&2
    fi
    cp "$template" "$config.new"
    mv "$config.new" "$config"
    cp "$template" "$seeded.new"
    mv "$seeded.new" "$seeded"
  )
fi
chmod 600 "$config" "$seeded" "$config.bak" 2>/dev/null || true
if [ "$#" -eq 0 ]; then
  set -- --config "$config"
fi
exec apexsim-server "$@"
