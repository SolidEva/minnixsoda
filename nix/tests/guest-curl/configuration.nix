# The integration-test guest plus curl: the gateway subtests call a
# declared VM's gateway from inside the guest, the way a client would
# (same layering as inference-gateway's guest-gateway).
{ pkgs, ... }:
{
  imports = [ ../guest/configuration.nix ];
  environment.systemPackages = [ pkgs.curl ];
}
