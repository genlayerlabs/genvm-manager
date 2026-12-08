# Turns one dependency-urls.json entry into its fixed-output derivation.
# Shared with `runner-script.py deps mirror-to-gcs --repair`, which uses it to
# check mirrored bytes against the pinned hash.
{ pkgs }:
entry:
let
  urls = [ entry.original_url ] ++ entry.alternative_urls;
  hash = entry.hash;
  store-name =
    if entry ? nix_der_name && entry.nix_der_name != null then entry.nix_der_name else entry.name;
in
if entry.fetcher == "fetchurl" then
  pkgs.fetchurl {
    name = store-name;
    inherit urls hash;
  }
else if entry.fetcher == "fetchzip" then
  pkgs.fetchzip (
    {
      name = store-name;
      inherit urls hash;
    }
    // (entry.fetcher_args or { })
  )
else
  throw "unknown fetcher: ${entry.fetcher} for ${entry.name}"
