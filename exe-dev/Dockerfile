# Kitchen on exe.dev (see README.md). Build from the repo root: docker build -f exe-dev/Dockerfile .
# To refresh the bundled kitchen, plow and latch to their latest releases, build with --no-cache:
# docker build --no-cache -f exe-dev/Dockerfile .
FROM node:22-bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl git procps python3 tmux \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -s /bin/bash kitchen \
    && install -d -o kitchen -g kitchen /home/kitchen/work
COPY exe-dev/start.sh exe-dev/login-watch.py exe-dev/plow_api.py exe-dev/plow-ssh-link exe-dev/kitchen.json \
    /opt/kitchen-exe/
COPY --chown=kitchen:kitchen exe-dev/CLAUDE.md /home/kitchen/work/CLAUDE.md
USER kitchen
ENV PATH=/home/kitchen/.local/bin:$PATH
# Claude Code updates itself; kitchen, plow and latch are their latest releases, from installers that check the
# release's checksums. latch is client-only and holds no login: on the VM its first command signs in as the agent by itself.
# Skipping Claude's first-run screens lets the sous start at once.
# The Claude, kitchen, plow and latch installers must match these checksums before they run; each changes only when its installer does.
ARG CLAUDE_INSTALL_SHA256=2c5506d110560bf618bbe88f678f2c2a0047c86a9c6585fc84976120b1de0b44
ARG KITCHEN_INSTALL_SHA256=8894d245538f28341f0cae4a239d9b5c078a7e6e0f5a22c447324ab645c7a283
ARG PLOW_INSTALL_SHA256=a2407c4dd89364a261c3dd063b903028a43dbbaef53a48106a8e7c3b78706720
ARG LATCH_INSTALL_SHA256=09d55abeb4546342c560c46032c9b6b8329247a99f9ad23c25a7c8e6ac247f72
RUN install_checked() { \
      f="/tmp/$1-install.sh"; url="$2"; sum="$3"; shell="$4"; shift 4; \
      curl -fsSL "$url" -o "$f" && echo "$sum  $f" | sha256sum -c - && "$shell" "$f" "$@" && rm "$f"; \
    } \
    && install_checked claude https://claude.ai/install.sh "$CLAUDE_INSTALL_SHA256" bash \
    && install_checked kitchen https://github.com/plow-pbc/kitchen/releases/latest/download/install.sh "$KITCHEN_INSTALL_SHA256" sh \
    && test -x "$HOME/.local/bin/kitchen" \
    && install_checked plow https://releases.plow.co/latch-cli/plow/install.sh "$PLOW_INSTALL_SHA256" sh \
    && test -x "$HOME/.local/bin/plow" \
    && install_checked latch https://releases.plow.co/latch-cli/install.sh "$LATCH_INSTALL_SHA256" sh --client-only --no-login \
    && test -x "$HOME/.local/bin/latch" \
    && python3 -c "import json, pathlib; p = pathlib.Path.home() / '.claude.json'; \
d = json.loads(p.read_text()) if p.exists() else {}; d['hasCompletedOnboarding'] = True; \
d.setdefault('projects', {})['/home/kitchen/work'] = {'hasTrustDialogAccepted': True}; p.write_text(json.dumps(d))"
# exe.dev runs the command as root and logs ssh in as kitchen. The links put claude, kitchen, plow and latch on
# the PATH of a plain `ssh NAME.exe.xyz COMMAND` too, and plow-ssh-link, which the sous runs when the owner asks for
# SSH access (kitchen.json lets it do so without approval), on every PATH.
USER root
RUN ln -s /home/kitchen/.local/bin/claude /home/kitchen/.local/bin/kitchen /home/kitchen/.local/bin/plow \
    /home/kitchen/.local/bin/latch /opt/kitchen-exe/plow-ssh-link /usr/local/bin/
LABEL exe.dev/login-user=kitchen \
      org.opencontainers.image.source=https://github.com/plow-pbc/kitchen
CMD ["/opt/kitchen-exe/start.sh"]
