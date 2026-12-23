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
  # From the options: `config` already throws when an assertion failed.
  failed = home: map (a: a.message) (lib.filter (a: !a.assertion) home.options.assertions.value);
  builds = home: (builtins.tryEval home.activationPackage.drvPath).success;

  plain = evaluate { };
  broken = evaluate {
    assertions = [
      {
        assertion = false;
        message = "another module's requirement";
      }
      {
        # Only a failed assertion's message may be looked at.
        assertion = true;
        message = throw "the message of an assertion that holds was evaluated";
      }
    ];
  };
in
assert lib.assertMsg (
  failed plain == [ ]
) "a valid configuration fails: ${toString (failed plain)}";
assert lib.assertMsg (builds plain) "a valid configuration does not build";
assert lib.assertMsg (
  failed broken == [ "another module's requirement" ]
) "another module's failing assertion was lost";
assert lib.assertMsg (!builds broken) "a failing assertion does not stop the build";
runCommand "systeml-home-manager-module-check" { } "touch $out"
