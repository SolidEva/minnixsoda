# Integration test for the SSH-readiness guarantee of `soda start --net`
# (see `wait_for_ready` / `is_ssh_ready` in crates/cli): a detached start must
# not return until the guest is actually reachable over SSH, not merely until
# the supervisor's control socket is up.
#
# The supervisor binds its control socket *before* the guest boots, and only
# becomes reachable over SSH once the guest is up (see the "SSH forward" step in
# crates/supervisor/src/supervise.rs). A start that returned on the control
# socket alone would print its "VM is up / soda ssh <vm>" banner while a
# following `soda ssh` still failed. This test drives the real `soda start --net`
# and asserts the SSH path is already working the moment the command returns.
#
# Like persist-modes, the guest is prebuilt here (the test VM has no network)
# and handed to minnixsoda through its MINNIXSODA_NIX_BUILD seam. Needs nested
# virtualization on the build host.
# Run: nix build .#checks.x86_64-linux.start-ssh-ready
{ nixpkgs, minnixsoda }:
{ pkgs, lib, ... }:
let
  guest = import ../guest/mkGuest.nix {
    guestDir = ./guest;
    system = pkgs.stdenv.hostPlatform.system;
    nixpkgs = nixpkgs.outPath;
  };

  fakeNixBuild = pkgs.writeShellScript "fake-nix-build" ''
    printf '%s\n' ${guest.kernel} ${guest.initrd} ${guest.store} ${guest.toplevel}
  '';

  # minnixsoda as the unprivileged user, with a short runtime dir (unix socket
  # paths must stay under SUN_LEN).
  sb = pkgs.writeShellScriptBin "sb" ''
    exec ${pkgs.util-linux}/bin/runuser -u alice -- env \
      HOME=/home/alice XDG_RUNTIME_DIR=/run/sb \
      MINNIXSODA_NIX_BUILD=${fakeNixBuild} \
      ${lib.getExe minnixsoda} "$@"
  '';
in
{
  name = "minnixsoda-start-ssh-ready";

  nodes.machine = {
    virtualisation = {
      memorySize = 4096;
      cores = 2;
      diskSize = 4096;
    };
    boot.kernelModules = [
      "kvm-amd"
      "kvm-intel"
    ];
    users.users.alice = {
      isNormalUser = true;
      extraGroups = [ "kvm" ];
    };
    systemd.tmpfiles.rules = [ "d /run/sb 0700 alice users -" ];
    environment.systemPackages = [
      sb
      pkgs.openssh
    ];
  };

  testScript = ''
    VM = "boot"
    D = f"/home/alice/.local/share/minnixsoda/{VM}"
    RT = "/run/sb/minnixsoda"

    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -c /dev/kvm")

    machine.succeed("sb create boot --disk 1G --home-disk 256M --cpus 1")

    with subtest("a detached `start --net` does not return until SSH works"):
        # Detached start: its output goes to a file so the backgrounded supervisor
        # never holds the test driver's pipe open. `soda start --net` blocks until
        # the guest is reachable over SSH, so by the time this returns the SSH path
        # is already up.
        machine.succeed("rm -f /tmp/start.log")
        machine.succeed(f"sb start {VM} --net >/tmp/start.log 2>&1")
        log: str = machine.succeed("cat /tmp/start.log")
        # The command announces success only after SSH is confirmed ready.
        assert f"VM '{VM}' is up" in log, log
        assert f"soda ssh {VM}" in log, log

        # The control socket is (of course) up too — but the point of the fix is
        # that it is not the *only* thing start waited on.
        machine.succeed(f"test -S {RT}/{VM}/control.sock")
        # And the SSH endpoint the CLI uses is published and connects.
        machine.succeed(f"test -s {RT}/{VM}/ssh.endpoint")

        # The decisive assertion: SSH is usable immediately, with no poll or retry
        # loop on the test side. Before the fix, `start --net` returned on the
        # control socket alone and this very first `soda ssh` could fail because
        # the guest had not finished booting.
        out: str = machine.succeed(f"sb ssh {VM} -- 'echo ready; hostname'")
        assert "ready" in out, out

    with subtest("the guest is fully up, and a restart stays SSH-ready"):
        # Not just a listening port: the guest reached multi-user and sshd is up.
        machine.wait_until_succeeds(f"sb ssh {VM} -- 'systemctl is-active sshd'", timeout=120)

        # A restart exercises the same readiness gate again (the control socket
        # rebinds, the endpoint is re-published, and start still waits for SSH).
        machine.succeed(f"sb stop {VM}")
        # The supervisor releases the data-disk lock last, so a free lock means the
        # stop has fully completed (the lock file stays; only the lock is released).
        machine.wait_until_succeeds(f"flock -n {D}/data.img.lock true", timeout=300)
        machine.succeed("rm -f /tmp/start2.log")
        machine.succeed(f"sb start {VM} --net >/tmp/start2.log 2>&1")
        log2: str = machine.succeed("cat /tmp/start2.log")
        assert f"VM '{VM}' is up" in log2, log2
        machine.succeed(f"sb ssh {VM} -- 'echo ready' | grep -q ready")

    machine.succeed(f"sb stop {VM}")
  '';
}
