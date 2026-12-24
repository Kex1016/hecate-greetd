# Logging in through the real greetd and PAM, with this repository's module: a wrong password, a
# right one, one that has expired (changed, refused, left half-way) and names that were typed.
#
# Two stand-ins, so that no compositor or shell is built: a `hecate` that only runs what it is
# told to autostart, and a `hecate-shell greeter` whose keys and eyes are the test script.
{ self, pkgs }:
let
  hecate = pkgs.writeShellApplication {
    name = "hecate";
    runtimeInputs = [
      pkgs.jq
      pkgs.coreutils
    ];
    text = ''
      case "''${1-}" in
        validate) jq -e . "$2" > /dev/null ;;
        msg)
          if [ "$2" = exit ]; then kill "$(cat "$XDG_RUNTIME_DIR/hecate.pid")"; fi
          ;;
        --config)
          echo $$ > "$XDG_RUNTIME_DIR/hecate.pid"
          trap 'kill "$ui" 2> /dev/null; exit 0' TERM
          HECATE_SOCKET=$XDG_RUNTIME_DIR/hecate.sock
          export HECATE_SOCKET
          "$(jq -r '.autostart[0][0]' "$HECATE_GREETD_BASE_CONFIG")" ui &
          ui=$!
          wait "$ui"
          ;;
      esac
    '';
  };

  # What the supervisor says goes to `heard`, what is written to `keys` goes to the supervisor.
  shell = pkgs.writeShellScriptBin "hecate-shell" ''
    [ "$1" = greeter ] || exit 9
    dir=/run/screen
    ${pkgs.coreutils}/bin/rm -f "$dir/keys" "$dir/heard"
    ${pkgs.coreutils}/bin/mkfifo -m 0600 "$dir/keys"
    ${pkgs.coreutils}/bin/cat <&3 > "$dir/heard" &
    # Open for both, so the end of one line is not the end of the pipe.
    exec ${pkgs.coreutils}/bin/cat <> "$dir/keys" >&3
  '';

  session =
    pkgs.runCommand "probe-session"
      {
        passthru.providedSessions = [ "hecate" ];
        # The daemon PAM started writes the login keyring once someone wants secrets of it.
        probe = pkgs.writeShellScript "probe" ''
          ${pkgs.gnome-keyring}/bin/gnome-keyring-daemon --start --components=secrets
          ${pkgs.coreutils}/bin/id -un >> /run/logins
          exec ${pkgs.coreutils}/bin/sleep infinity
        '';
      }
      ''
        mkdir -p $out/share/wayland-sessions
        printf '[Desktop Entry]\nName=hecate\nExec=%s\nDesktopNames=hecate\n' "$probe" \
          > $out/share/wayland-sessions/hecate.desktop
      '';
in
pkgs.testers.runNixOSTest {
  name = "hecate-greetd-login";

  nodes.machine =
    { config, lib, ... }:
    {
      imports = [ self.nixosModules.default ];

      services.hecate-greetd = {
        enable = true;
        hecatePackage = hecate;
        shellPackage = shell;
        package = pkgs.callPackage ../package.nix {
          inherit hecate;
          hecate-shell = shell;
        };
        fonts = [ ];
        users = [
          "alice"
          "bob"
        ];
      };
      services.displayManager.sessionPackages = [ session ];
      systemd.tmpfiles.rules = [
        "d /run/screen 0700 greeter greeter"
        # every session writes its user's name here
        "f /run/logins 0666"
      ];

      users.users = lib.genAttrs [ "alice" "bob" "carol" ] (name: {
        isNormalUser = true;
        initialPassword = "${name}-first";
      });
      assertions = [
        {
          assertion = config.services.greetd.package.patches or [ ] != [ ];
          message = "greetd is the unpatched one";
        }
      ];
    };

  testScript = ''
    import json
    import time

    NOT_CHANGED = "The password was not changed."


    class Screen:
        """The login screen: one conversation after another."""

        id = 0
        seen = 0

        def say(self, **line):
            machine.succeed(f"printf '%s\\n' '{json.dumps(line)}' > /run/screen/keys")

        def lines(self):
            return [json.loads(l) for l in machine.succeed("cat /run/screen/heard").splitlines()]

        def hear(self):
            """Everything up to the next prompt, success or failure."""
            until = ("prompt", "success", "failure", "launch_failed")
            deadline = time.monotonic() + 60
            while time.monotonic() < deadline:
                new = self.lines()[self.seen :]
                for n, line in enumerate(new):
                    if line["type"] in until:
                        self.seen += n + 1
                        machine.log(f"heard {new[: n + 1]}")
                        assert all(l["id"] == self.id for l in new[: n + 1])
                        return new[: n + 1]
                time.sleep(0.2)
            raise Exception(f"nothing more was said: {new}")

        def opened(self):
            """A new screen came up; what it was given."""
            machine.wait_until_succeeds("grep -q choices /run/screen/heard")
            self.seen = 1
            return self.lines()[0]

        def start(self, user):
            Screen.id += 1
            self.say(type="start", id=self.id, user=user)
            return self.hear()

        def answer(self, text):
            self.say(type="answer", id=self.id, text=text)
            return self.hear()

        def launch(self):
            self.say(type="launch", id=self.id, session="hecate")


    def sessions():
        return machine.succeed("cat /run/logins 2> /dev/null || true").split()


    def last(lines):
        return lines[-1]["type"]


    def shadow(user):
        return machine.succeed(f"getent shadow {user}")


    def logs_in(user):
        before = len(sessions())
        machine.succeed("cp /run/screen/heard /tmp/heard-before; rm /run/screen/heard")
        screen.launch()
        machine.wait_until_succeeds(f"[ $(wc -l < /run/logins) -gt {before} ]")
        assert sessions()[-1] == user, sessions()
        # the session says who it is before it sleeps
        machine.wait_until_succeeds(f"pkill -u {user} -f 'sleep infinity'")
        screen.opened()


    def opens_nothing():
        before = sessions()
        screen.launch()
        time.sleep(2)
        assert sessions() == before, sessions()


    screen = Screen()
    machine.wait_for_unit("greetd.service")
    choices = screen.opened()
    assert [u["name"] for u in choices["users"]] == ["alice", "bob"], choices

    with subtest("a wrong password"):
        assert last(screen.start("alice")) == "prompt"
        assert screen.answer("wrong")[-1] == {"type": "failure", "id": screen.id, "text": ""}
        opens_nothing()

    with subtest("the right password"):
        screen.start("alice")
        assert last(screen.answer("alice-first")) == "success"
        logs_in("alice")

    with subtest("the first login makes the keyring"):
        screen.start("bob")
        assert last(screen.answer("bob-first")) == "success"
        logs_in("bob")
        machine.wait_until_succeeds("test -s /home/bob/.local/share/keyrings/login.keyring")

    machine.succeed("chage -d 0 bob")
    expired = shadow("bob")

    def reach_the_new_password():
        """Up to the first question for a new password; pam_unix asks for the old one again."""
        screen.start("bob")
        said = screen.answer("bob-first")
        assert last(said) == "prompt", said
        assert any("password" in l["text"].lower() for l in said[:-1]), said
        if "new" not in said[-1]["text"].lower():
            said = screen.answer("bob-first")
        assert "new" in said[-1]["text"].lower(), said
        return said

    with subtest("an expired password: two that differ change nothing"):
        said = reach_the_new_password()
        for n in range(20):
            if last(said) != "prompt":
                break
            said = screen.answer(f"differs-every-time-{n}")
        assert said[-1] == {"type": "failure", "id": screen.id, "text": NOT_CHANGED}, said
        opens_nothing()
        assert shadow("bob") == expired

    with subtest("an expired password: leaving half-way opens nothing"):
        reach_the_new_password()
        screen.say(type="cancel", id=screen.id)
        opens_nothing()
        assert shadow("bob") == expired

    with subtest("an expired password: the wrong one never gets that far"):
        screen.start("bob")
        assert screen.answer("wrong")[-1]["text"] == ""
        assert shadow("bob") == expired

    with subtest("an expired password: changed, and in"):
        reach_the_new_password()
        said = screen.answer("a much better one 9")
        assert last(said) == "prompt", said
        assert last(screen.answer("a much better one 9")) == "success"
        assert shadow("bob") != expired
        logs_in("bob")
        screen.start("bob")
        assert last(screen.answer("bob-first")) == "failure"
        screen.start("bob")
        assert last(screen.answer("a much better one 9")) == "success"
        logs_in("bob")

    with subtest("typed names: nobody can tell who exists"):
        heard = {}
        for user in ["carol", "nobody-by-this-name"]:
            asked = screen.start(user)
            at = time.monotonic()
            said = screen.answer("wrong")
            took = time.monotonic() - at
            assert took >= 3, f"{user}: {took}"
            heard[user] = [[{**l, "id": 0} for l in lines] for lines in (asked, said)]
        assert heard["carol"] == heard["nobody-by-this-name"], heard
        assert last(screen.start("carol")) == "prompt"
        assert last(screen.answer("carol-first")) == "success"
        logs_in("carol")
        machine.fail("journalctl -b -t hecate-greetd | grep nobody-by-this-name")

    with subtest("no password in any log"):
        machine.fail("journalctl -b | grep -e bob-first -e 'much better one' -e differs-every")
  '';
}
