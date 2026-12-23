# The home-manager module evaluated in a real home-manager configuration.
#
# SystemL takes over from systemd, so home-manager's "systemd supports only
# Linux" must not fail a Darwin configuration. Every other module's assertions
# must keep failing it.
{
  lib,
  pkgs,
  runCommand,
  home-manager,
  module,
}:
let
  evaluate =
    extra:
    (home-manager.lib.homeManagerConfiguration {
      inherit pkgs;
      modules = [
        module
        extra
        {
          home = {
            username = "someone";
            homeDirectory = "/home/someone";
            stateVersion = "25.11";
          };
          systemd.user.services.probe.Service.ExecStart = "/bin/echo probe";
        }
      ];
    });
  builds = home: (builtins.tryEval home.activationPackage.drvPath).success;

  # home-manager throws on any access to a configuration with a failed
  # assertion, so the cause is shown by two configurations that differ only in
  # whether the other module's assertion holds.
  withRequirement =
    assertion:
    evaluate {
      assertions = [
        {
          inherit assertion;
          message =
            if assertion then throw "the message of an assertion that holds was read" else "a requirement";
        }
      ];
    };

  activation = home: home.config.home.activation.reloadSystemd.data;
  signed = activation (evaluate {
    systeml.signingIdentity = "An Identity";
  });
in
assert lib.assertMsg (
  pkgs.stdenv.hostPlatform.isDarwin
  ->
    lib.hasInfix "--sign 'An Identity'" signed && !lib.hasInfix "codesign" (activation (evaluate { }))
) "the binary is not signed exactly when an identity is set";
assert lib.assertMsg (builds (withRequirement true)) "a valid configuration does not build";
assert lib.assertMsg (
  !builds (withRequirement false)
) "another module's failing assertion does not stop the build";
runCommand "systeml-home-manager-module-check" { } "touch $out"
