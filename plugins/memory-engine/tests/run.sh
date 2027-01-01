#!/bin/sh
# Shell tests for libexec/me-hook, the ADR-0020 client. POSIX sh: `sh tests/run.sh [case ...]`, under dash and under
# macOS /bin/sh (bash 3.2). Every case runs under a scratch HOME; the helper's process tree runs on a PATH holding
# only the utilities it may use, so any other command fails the case.
HERE=$(cd "$(dirname "$0")" && pwd -P)
PLUGIN=${HERE%/tests}
REPO=${PLUGIN%/plugins/memory-engine}

for tool in python3 git pgrep curl openssl; do
	command -v "$tool" >/dev/null 2>&1 || {
		printf 'missing prerequisite: %s\n' "$tool" >&2
		exit 2
	}
done

GIT_BIN=$(command -v git)
case $(uname) in
Darwin)
	GIT_BIN=$(xcrun -f git 2>/dev/null || command -v git)
	CASE_LOCALE=en_US.UTF-8
	;;
*) CASE_LOCALE=C.UTF-8 ;;
esac

T=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/me hook.XXXXXX")" && pwd -P) || exit 2
cleanup() {
	for f in "$T"/*/stub*.pid; do
		[ -f "$f" ] && kill "$(cat "$f")" 2>/dev/null
	done
	pkill -f "$T/" 2>/dev/null
	rm -rf "$T"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

TOKV=me_00000000000000000000000000000000
NL='
'

fail() {
	printf '%s\n' "$*"
	exit 1
}

# mkrbin DIR fake|real|none: the helper's whole PATH.
mkrbin() {
	mkdir -p "$1"
	for u in sh mkdir mv rm cat date wc; do
		ln -s "$(command -v "$u")" "$1/$u"
	done
	ln -s "$GIT_BIN" "$1/git"
	case $2 in
	fake) ln -s "$HERE/fake-curl" "$1/curl" ;;
	real) ln -s "$(command -v curl)" "$1/curl" ;;
	esac
}

# wrap NAME BODY: replace one utility of the case's PATH with a script; BODY runs before the real one and sees "$@". The
# real one gets the system's PATH: it can itself be a stand-in that looks for the next utility of its name (Claude Code's
# rm guard), and would find this script.
wrap() {
	_real=$(command -v "$1")
	rm -f "$RB/$1"
	printf '#!/bin/sh\n%s\nPATH=/usr/bin:/bin exec %s "$@"\n' "$2" "$_real" >"$RB/$1"
	chmod 755 "$RB/$1"
}

setup_case() {
	HOME=$C/home
	export HOME
	unset XDG_CONFIG_HOME XDG_STATE_HOME GIT_DIR GIT_WORK_TREE CLAUDE_PROJECT_DIR CLAUDE_CODE_SESSION_ID http_proxy https_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY all_proxy
	GIT_CONFIG_NOSYSTEM=1
	GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com
	export GIT_CONFIG_NOSYSTEM GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
	LC_ALL=$CASE_LOCALE
	export LC_ALL
	S=$HOME/.local/state/memory-engine
	O=$S/outbox
	TOKF=$HOME/.config/memory-engine/secrets/token
	mkdir -p "$C/plugin" "$C/curl.d"
	cp -R "$PLUGIN/libexec" "$C/plugin/"
	HB=$C/plugin/libexec/me-hook
	RB=$C/rbin
	mkrbin "$RB" fake
	FAKE_CURL_DIR=$C/curl.d
	export FAKE_CURL_DIR
	URL=http://127.0.0.1:9
	DEV=
	printf '{"hook_event_name":"PostToolUse"}' >"$C/in"
}

# hook SUB [URL [DEV]] < input: run the helper as a hook does, on the restricted PATH, with the plugin's options in
# the environment as Claude Code exports them.
hook() {
	_sub=$1
	CLAUDE_PLUGIN_OPTION_ME_URL=${2-$URL} CLAUDE_PLUGIN_OPTION_DEV_ROOT=${3-$DEV} PATH=$RB /bin/sh "$HB" "$_sub" \
		>"$C/out" 2>"$C/err"
	_rc=$?
	[ "$_rc" -eq 0 ] || fail "hook $_sub exited $_rc"
	if [ "$_sub" != session-start ]; then
		[ ! -s "$C/out" ] || fail "$_sub printed on stdout: $(cat "$C/out")"
	fi
}

# flush_fg: one flush in the foreground, as the watcher would run it from a hook's environment.
flush_fg() {
	PATH=$RB /bin/sh "$HB" flush </dev/null >"$C/fout" 2>&1
}

# settle: wait until no hook of the case runs. macOS's pgrep misses a process in the middle of an exec, as a detached flush
# is when it starts, so only two misses in a row mean none.
settle() {
	_i=0
	while pgrep -f "$C/plugin/libexec/me-hook" >/dev/null 2>&1 || pgrep -f "$C/plugin/libexec/me-hook" >/dev/null 2>&1; do
		_i=$((_i + 1))
		[ "$_i" -lt 100 ] || fail "flushers still running after 10 s"
		sleep 0.1
	done
}

token() {
	mkdir -p "${TOKF%/*}"
	printf '%s\n' "$TOKV" >"$TOKF"
}

# events [DIR]: the queued event directories, in glob (order-key) order, one name per line.
events() {
	for _e in "${1-$O}"/[0-9]*; do
		[ -d "$_e" ] && printf '%s\n' "${_e##*/}"
	done
}

count() {
	_n=0
	for _e in "${1-$O}"/[0-9]*; do
		[ -d "$_e" ] && _n=$((_n + 1))
	done
	printf '%s\n' "$_n"
}

eq() {
	[ "$1" = "$2" ] || fail "${3:-mismatch}: got [$1], want [$2]"
}

py() {
	_code=$1
	shift
	python3 -I -c "$_code" "$@"
}

# header EVENTDIR NAME: the value of one header line, or nothing.
header() {
	while IFS= read -r _l; do
		case $_l in "$2: "*) printf '%s\n' "${_l#"$2: "}" ;; esac
	done <"$1/headers"
}

# ---------------------------------------------------------------- item 1: manifest and registration

t_registration() {
	[ ! -e "$PLUGIN/bin" ] && [ ! -L "$PLUGIN/bin" ] || fail "a bin/ entry makes claude.ai refuse the plugin"
	py '
import json, sys
d = json.load(open(sys.argv[1]))
events = ["SessionStart", "UserPromptSubmit", "SubagentStart", "PostToolUse", "PostToolUseFailure",
          "Stop", "StopFailure", "SubagentStop", "PostCompact", "SessionEnd"]
hooks = d["hooks"]
assert sorted(hooks) == sorted(events), sorted(hooks)
forgot = {"matcher": "mcp__plugin_memory-engine_me__forget", "hooks": [
    {"type": "command", "command": "/bin/sh", "args": ["${CLAUDE_PLUGIN_ROOT}/libexec/me-hook", "forgot"], "timeout": 5}]}
for e in events:
    sub = {"SessionStart": "session-start", "SessionEnd": "session-end"}.get(e, "capture")
    want = [{"hooks": [{"type": "command", "command": "/bin/sh",
                        "args": ["${CLAUDE_PLUGIN_ROOT}/libexec/me-hook", sub],
                        "timeout": 8 if e == "SessionStart" else 5}]}]
    if e in ("PostToolUse", "PostToolUseFailure"):
        want.append(forgot)
    assert hooks[e] == want, (e, hooks[e])
' "$PLUGIN/hooks/hooks.json" || fail "hooks.json is not the ten ADR-0020 handlers and the two of a forget"
	for never in PreCompact PreModelSwitch WorktreeCreate WorktreeRemove MessageDisplay async user_config; do
		! grep -q "$never" "$PLUGIN/hooks/hooks.json" || fail "hooks.json names $never"
	done
}

t_version() {
	v=$(sed -n 's/^ME_VERSION=//p' "$PLUGIN/libexec/me-hook")
	py '
import json, sys
p = json.load(open(sys.argv[1]))
m = json.load(open(sys.argv[2]))
assert p["version"] == sys.argv[3], (p["version"], sys.argv[3])
assert [x["source"] for x in m["plugins"] if x["name"] == "memory-engine"] == ["./plugins/memory-engine"]
assert set(p["userConfig"]) == {"me_url", "kb_url", "dev_root"}
assert not any(o.get("sensitive") or o.get("required") for o in p["userConfig"].values())
' "$PLUGIN/.claude-plugin/plugin.json" "$REPO/.claude-plugin/marketplace.json" "$v" ||
		fail "plugin.json, marketplace.json and ME_VERSION disagree"
}

t_mcp_servers() {
	py '
import json, sys
p = json.load(open(sys.argv[1]))
helper = "exec /bin/sh \"$CLAUDE_PLUGIN_ROOT/libexec/me-hook\" headers "
want = {
    "me": {"type": "http", "url": "${user_config.me_url}/mcp",
           "headers": {"ME-Project-Dev-Root": "${user_config.dev_root}"},
           "headersHelper": helper + "me <<\x27ME_PROJECT_DIR\x27\n${CLAUDE_PROJECT_DIR}\nME_PROJECT_DIR"},
    "kb": {"type": "http", "url": "${user_config.kb_url}/mcp", "headersHelper": helper + "kb"},
}
assert p["mcpServers"] == want, p["mcpServers"]
for name, server in p["mcpServers"].items():
    assert "user_config" not in server["headersHelper"], name
    assert "${CLAUDE_PLUGIN_ROOT}" not in server["headersHelper"], name
assert all(not o.get("default") for o in p["userConfig"].values()), "a default names a host"
' "$PLUGIN/.claude-plugin/plugin.json" || fail "mcpServers is not the me and kb servers of #1028"
}

# helper_cmd SERVER DIR [SHELL]: the server's headersHelper string from plugin.json, ${CLAUDE_PROJECT_DIR} substituted
# textually as Claude Code does, run by SHELL -c from the plugin root on the restricted PATH.
helper_cmd() {
	py '
import json, sys
p = json.load(open(sys.argv[1]))
sys.stdout.write(p["mcpServers"][sys.argv[2]]["headersHelper"].replace("${CLAUDE_PROJECT_DIR}", sys.argv[3]))
' "$PLUGIN/.claude-plugin/plugin.json" "$1" "$2" >"$C/helper.cmd" || fail "no helper for $1"
	(cd "$C/plugin" && CLAUDE_PLUGIN_ROOT=$C/plugin PATH=$RB "${3:-/bin/sh}" -c "$(cat "$C/helper.cmd")") >"$C/hout" 2>"$C/herr"
}

t_helper_command() {
	token
	py '
import os, sys
for name in ["p \x27q é", "m $(touch marker.sub)", "b `touch marker.bq`"]:
    os.makedirs(os.path.join(sys.argv[1], "cmd", name))
os.makedirs(os.path.join(sys.argv[1], "cut", "a\nME_PROJECT_DIR\ntouch marker.cut"))
os.makedirs(os.path.join(sys.argv[1], "cut", "a"), exist_ok=True)
' "$C"
	# touch on the PATH, so that a path that did run as code would leave its marker.
	ln -s "$(command -v touch)" "$RB/touch"
	for sh in /bin/sh "$(command -v bash)" "$(command -v zsh)"; do
		[ -n "$sh" ] || continue
		for d in "$C"/cmd/*; do
			helper_cmd me "$d" "$sh" || fail "$sh: the me helper exited $?: $(cat "$C/herr")"
			eq "$(helper_json | sed -n 's/^ME-Project-Root: //p')" "$(pct_oracle "$d")" "$sh: root for [$d]"
		done
		d=$(py 'import os, sys; print([n for n in os.listdir(sys.argv[1]) if "\n" in n][0], end="")' "$C/cut")
		helper_cmd me "$C/cut/$d" "$sh" || fail "$sh: the me helper exited $? on a forged delimiter"
		eq "$(helper_json | sed -n 's/^ME-Project-Root: //p')" "$(pct_oracle "$C/cut/a")" "$sh: the cut path"
		helper_cmd kb "$C" "$sh" || fail "$sh: the kb helper exited $?"
		eq "$(helper_json)" "Authorization: Bearer $TOKV" "$sh: the kb helper"
	done
	set -- "$C"/marker.* "$C"/plugin/marker.*
	for m; do [ ! -e "$m" ] || fail "a helper ran code from a path: $m"; done
}

# The skill and the README name exactly the tools of the manifest's servers, with those that knowledge-base added since the
# plugin began: judge_query in its 0.2.0-rc.4, related_papers in its 0.2.0-rc.9, read_on in its 0.2.0-rc.12.
t_skill() {
	py '
import json, re, sys
plugin, skill_path, readme = sys.argv[1:4]
servers = json.load(open(plugin))["mcpServers"]
approved = {"me": ("recall", "remember", "forget", "set_level"), "kb": ("search_index", "read_on", "judge_query", "related_papers", "ingest_text", "ingest_url")}
assert set(servers) == set(approved), sorted(servers)
tools = {"mcp__plugin_memory-engine_%s__%s" % (k, t) for k, names in approved.items() for t in names}
skill = open(skill_path).read()
front = re.match(r"---\nname: memory\ndescription: \S.*\n---\n", skill)
assert front, skill[:200]
named = set(re.findall(r"mcp__[A-Za-z0-9_-]+", skill))
assert named == tools, sorted(named ^ tools)
for banned in ("mcp__memory-engine__", "memory_", "memory-engine-cli"):
    assert banned not in skill, banned
assert "Pruning and deletion are never yours" in skill
names = set(re.findall(r"mcp__plugin_memory-engine_[a-z]+__[a-z_]+", open(readme).read()))
assert names == tools, sorted(names ^ tools)
' "$PLUGIN/.claude-plugin/plugin.json" "$PLUGIN/skills/memory/SKILL.md" "$PLUGIN/README.md" ||
		fail "the skill or the README does not name exactly the tools the servers serve"
}

# ---------------------------------------------------------------- item 2: enqueue

# hook_as_pid SCRIPT SUB: run SCRIPT in a shell that then execs the helper, so SCRIPT knows the hook's pid as $$.
hook_as_pid() {
	CLAUDE_PLUGIN_OPTION_ME_URL=$URL CLAUDE_PLUGIN_OPTION_DEV_ROOT=$DEV PATH=$RB /bin/sh -c "$1"'
exec /bin/sh "$0" "$1"' "$HB" "$2" <"$C/in" >"$C/out" 2>"$C/err" || fail "hook exited $?"
}

t_body_identical() {
	py 'import sys; sys.stdout.buffer.write(bytes(range(256)))' >"$C/in"
	hook capture <"$C/in"
	printf 'a\r\nb\r\n' >"$C/in2"
	hook capture <"$C/in2"
	py 'import os, sys; sys.stdout.buffer.write(os.urandom(1 << 20))' >"$C/in3"
	hook capture <"$C/in3"
	set -- $(events)
	[ $# -eq 3 ] || fail "want 3 events, got $#"
	cmp "$C/in" "$O/$1/body" && cmp "$C/in2" "$O/$2/body" && cmp "$C/in3" "$O/$3/body" || fail "a body differs from its input"
}

t_envelope() {
	hook capture <"$C/in"
	id=$(events)
	py '
import re, sys, time
id, path = sys.argv[1], sys.argv[2]
m = re.fullmatch(r"([0-9]{10})-([0-9]{6})-([0-9]+)", id)
assert m, id
lines = open(path).read().split("\n")
assert lines[-1] == "", "headers must end with a line feed"
h = dict(l.split(": ", 1) for l in lines[:-1])
assert list(h) == ["ME-Event-Id", "ME-Event-Time", "ME-Event-Seq", "ME-Harness", "ME-Client-Version"], list(h)
assert h["ME-Event-Id"] == id
assert re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", id)
assert h["ME-Event-Time"] == time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(int(m.group(1)))), h
assert h["ME-Event-Seq"] == m.group(2)
assert h["ME-Harness"] == "claude-code" and h["ME-Client-Version"] == sys.argv[3], h
' "$id" "$O/$id/headers" "$(sed -n 's/^ME_VERSION=//p' "$PLUGIN/libexec/me-hook")" || fail "envelope off ADR-0020's grammar"
}

t_order() {
	for i in 1 2 3 4 5; do
		printf 'event %s' "$i" >"$C/in"
		hook capture <"$C/in"
	done
	i=0
	for id in $(events); do
		i=$((i + 1))
		eq "$(cat "$O/$id/body")" "event $i" "glob order"
	done
	eq "$i" 5 "event count"
}

t_seq_taken() {
	e=$(date +%s)
	mkdir -p "$O/seq" "$O/tmp" "$O/rejected"
	for d in 0 1 2 3; do : >"$O/seq/$((e + d)).0"; done
	hook capture <"$C/in"
	id=$(events)
	case $id in *-000001-*) ;; *) fail "want seq 000001, got $id" ;; esac
}

t_seq_bound() {
	e=$(date +%s)
	mkdir -p "$O/seq" "$O/tmp" "$O/rejected"
	py '
import os, sys
o, e = sys.argv[1], int(sys.argv[2])
for d in range(4):
    for n in range(1000):
        open("%s/seq/%d.%d" % (o, e + d, n), "w").close()
' "$O" "$e"
	hook capture <"$C/in"
	eq "$(count)" 0 "events queued with every seq taken"
	rm -rf "$O/seq"
	mkdir "$O/seq"
	chmod 500 "$O/seq"
	hook capture <"$C/in"
	chmod 700 "$O/seq"
	eq "$(count)" 0 "events queued with a read-only seq/"
	set -- "$O"/tmp/*
	[ ! -e "$1" ] || fail "tmp/ not empty: $*"
}

t_pid_reuse() {
	hook_as_pid 'mkdir -p "$HOME/.local/state/memory-engine/outbox/tmp/$$/stale"' capture
	eq "$(count)" 1 "events"
	[ ! -e "$O/$(events)/stale" ] || fail "the leftover tmp dir was published"
}

t_id_collision() {
	hook_as_pid 'o=$HOME/.local/state/memory-engine/outbox; e=$(date +%s); mkdir -p "$o/tmp" "$o/seq" "$o/rejected"
for d in 0 1 2 3; do mkdir -p "$o/$((e + d))-000000-$$"; printf old >"$o/$((e + d))-000000-$$/body"; done' capture
	n=0
	for id in $(events); do
		case $id in
		*-000000-*) eq "$(cat "$O/$id/body")" old "an existing event changed" ;;
		*-000001-*) n=$((n + 1)) ;;
		esac
		set -- "$O/$id"/[0-9]*
		[ ! -e "$1" ] || fail "an event was nested inside $id"
	done
	eq "$n" 1 "the new event under the next seq"
}

t_rejected_collision() {
	hook_as_pid 'o=$HOME/.local/state/memory-engine/outbox; e=$(date +%s); mkdir -p "$o/tmp" "$o/seq" "$o/rejected"
for d in 0 1 2 3; do mkdir -p "$o/rejected/$((e + d))-000000-$$"; done' capture
	case $(events) in *-000001-*) ;; *) fail "want the next seq, got $(events)" ;; esac
}

t_tree_heals() {
	hook capture <"$C/in"
	for d in "$O/tmp" "$O/seq"; do
		rm -rf "$d"
		hook capture <"$C/in"
		[ -d "$d" ] || fail "$d was not recreated"
	done
	eq "$(count)" 3 "events"
}

t_seq_concurrent() {
	i=0
	while [ "$i" -lt 30 ]; do
		CLAUDE_PLUGIN_OPTION_ME_URL=$URL PATH=$RB /bin/sh "$HB" capture <"$C/in" >/dev/null 2>&1 &
		i=$((i + 1))
	done
	wait
	settle
	eq "$(count)" 30 "events"
	dups=$(events | cut -d- -f1,2 | sort | uniq -d)
	[ -z "$dups" ] || fail "seqs reserved twice in one second: $dups"
}

t_headers_write_fail() {
	# A header line longer than a 512-byte file-size limit makes printf fail midway (EFBIG, SIGXFSZ ignored): the event
	# must be abandoned, not published with a truncated envelope.
	d=$C/p
	for i in 1 2 3 4 5 6 7 8; do d=$d/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done
	mkdir -p "$d"
	CLAUDE_PLUGIN_OPTION_ME_URL=$URL CLAUDE_PROJECT_DIR=$d PATH=$RB /bin/sh -c 'trap "" XFSZ; ulimit -f 1; exec /bin/sh "$0" capture' \
		"$HB" <"$C/in" >"$C/out" 2>&1 || fail "capture exited $?"
	eq "$(count)" 0 "events published with a failed header write"
}

t_body_write_fail() {
	wrap cat "[ \$# -eq 0 ] && { $(command -v dd) bs=1 count=3 2>/dev/null; exit 1; }"
	hook capture <"$C/in"
	eq "$(count)" 0 "events"
	set -- "$O"/tmp/*
	[ ! -e "$1" ] || fail "tmp/ not empty: $*"
}

t_endpoint() {
	hook capture http://127.0.0.1:9/ <"$C/in"
	eq "$(cat "$O/endpoint")" http://127.0.0.1:9 "recorded endpoint"
	hook capture https://example.com/me <"$C/in"
	eq "$(cat "$O/endpoint")" https://example.com/me "changed endpoint"
	for bad in '' '${user_config.me_url}' ftp://x 'http://a b'; do
		hook capture "$bad" <"$C/in"
		eq "$(cat "$O/endpoint")" https://example.com/me "endpoint after [$bad]"
	done
	eq "$(count)" 6 "every event queued"
}

t_options_absent() {
	PATH=$RB /bin/sh "$HB" capture <"$C/in" >"$C/out" 2>&1 || fail "capture without options exited $?"
	[ ! -s "$C/out" ] || fail "capture without options printed"
	eq "$(count)" 1 "events without options"
	[ ! -e "$O/endpoint" ] || fail "an endpoint was recorded without me_url"
	! grep -q Dev-Root "$O/$(events)/headers" || fail "a dev root was sent without dev_root"
}

t_side_duties_fail() {
	hook capture http://127.0.0.1:9 <"$C/in"
	wrap mv 'case $1 in *.endpoint) exit 1 ;; esac'
	hook capture https://example.com/new <"$C/in"
	[ ! -e "$O/endpoint" ] || fail "a failed endpoint update left $(cat "$O/endpoint")"
	eq "$(count)" 2 "events"
}

t_silent() {
	env -u HOME PATH="$RB" CLAUDE_PLUGIN_OPTION_ME_URL="$URL" /bin/sh "$HB" capture <"$C/in" >"$C/out" 2>&1 || fail "no HOME: exit $?"
	[ ! -s "$C/out" ] || fail "no HOME: printed $(cat "$C/out")"
	mkdir -p "$HOME/.local"
	: >"$HOME/.local/state"
	hook capture <"$C/in"
	rm "$HOME/.local/state"
	hook capture </dev/null
	eq "$(count)" 1 "events"
	[ ! -s "$O/$(events)/body" ] || fail "empty stdin gave a body"
}

t_modes() {
	hook capture <"$C/in"
	hook session-start <"$C/in"
	out=$(find "$S" \( -type d ! -perm 700 \) -o \( -type f ! -perm 600 \))
	[ -z "$out" ] || fail "wrong modes: $out"
}

t_real_no_token_argv() {
	! grep -n 'CLAUDE_CODE_OAUTH_TOKEN=' "$HERE/real-claude.sh" "$HERE/real_mcp.py" ||
		fail "the real run assigns the credential on a command line"
	grep -q 'os.execve' "$HERE/real-claude.sh" || fail "real-claude.sh no longer builds the environment with execve"
}

# ---------------------------------------------------------------- item 4: project facts

mkrepo() {
	git init -q -b main "$1" && git -C "$1" commit -q --allow-empty -m init
}

last() {
	events | tail -n 1
}

# facts_of [DIR]: capture with CLAUDE_PROJECT_DIR=DIR and print the event's ME-Project-* lines.
facts_of() {
	CLAUDE_PROJECT_DIR=$1
	export CLAUDE_PROJECT_DIR
	hook capture <"$C/in"
	_l=$(last)
	while IFS= read -r _h; do
		case $_h in ME-Project-*) printf '%s\n' "$_h" ;; esac
	done <"$O/$_l/headers"
}

# pct_oracle VALUE: ADR-0020 §3's encoding, computed independently.
pct_oracle() {
	py '
import os, sys
v = os.fsencode(sys.argv[1])
print("".join(chr(b) if 0x21 <= b <= 0x7E and chr(b) not in "%\"\\" else "%%%02X" % b for b in v))
' "$1"
}

t_facts_repo() {
	mkrepo "$C/r"
	git -C "$C/r" checkout -q -b feat/x
	git -C "$C/r" remote add upstream git@example.org:up/proj.git
	git -C "$C/r" remote add origin https://ci-user:not-a-secret@example.com/org/proj.git
	DEV=/x/dev
	got=$(facts_of "$C/r")
	want="ME-Project-Root: $(pct_oracle "$C/r")
ME-Project-Dev-Root: /x/dev
ME-Project-Upstream-Url: example.org:up/proj.git
ME-Project-Origin-Url: https://example.com/org/proj.git
ME-Project-Branch: feat/x"
	eq "$got" "$want" "facts"
}

t_facts_worktree() {
	mkrepo "$C/r"
	git -C "$C/r" worktree add -q -b wt "$C/w"
	eq "$(facts_of "$C/w")" "ME-Project-Root: $(pct_oracle "$C/r")
ME-Project-Branch: wt" "linked worktree facts"
}

t_facts_subdir() {
	mkrepo "$C/r"
	mkdir -p "$C/r/a/b"
	eq "$(facts_of "$C/r/a/b")" "ME-Project-Root: $(pct_oracle "$C/r")
ME-Project-Branch: main" "subdirectory facts"
}

t_facts_detached() {
	mkrepo "$C/r"
	git -C "$C/r" checkout -q --detach
	eq "$(facts_of "$C/r")" "ME-Project-Root: $(pct_oracle "$C/r")" "detached facts"
}

t_facts_non_git() {
	mkdir "$C/plain"
	DEV=/x/dev
	eq "$(facts_of "$C/plain")" "ME-Project-Root: $(pct_oracle "$C/plain")
ME-Project-Dev-Root: /x/dev" "non-git facts"
}

t_facts_cwd() {
	mkrepo "$C/r"
	git -C "$C/r" remote add origin https://example.com/o/r.git
	mkrepo "$C/other"
	git -C "$C/other" checkout -q -b elsewhere
	git -C "$C/other" remote add origin https://example.com/o/other.git
	ref=$(facts_of "$C/r")
	got1=$(cd / && facts_of "$C/r")
	got2=$(cd "$C/other" && facts_of "$C/r")
	got3=$(GIT_DIR=$C/other/.git && export GIT_DIR && facts_of "$C/r")
	eq "$got1" "$ref" "facts from /"
	eq "$got2" "$ref" "facts from another repository"
	eq "$got3" "$ref" "facts with GIT_DIR set"
}

t_facts_insteadof() {
	mkrepo "$C/r"
	git -C "$C/r" config url.https://example.com/.insteadOf ex:
	git -C "$C/r" remote add origin ex:org/proj
	case $(facts_of "$C/r") in *"ME-Project-Origin-Url: https://example.com/org/proj"*) ;; *) fail "insteadOf not applied" ;; esac
}

t_userinfo() {
	mkrepo "$C/r"
	git -C "$C/r" remote add origin x
	while IFS='|' read -r in want; do
		git -C "$C/r" remote set-url origin "$in"
		got=$(facts_of "$C/r" | sed -n 's/^ME-Project-Origin-Url: //p')
		eq "$got" "$want" "userinfo of $in"
	done <<'EOF'
https://user:secret@example.com/o/r.git|https://example.com/o/r.git
https://tok123@example.com/o/r|https://example.com/o/r
https://a@b@example.com/o/r|https://example.com/o/r
ssh://git@example.com:22/o/r.git|ssh://example.com:22/o/r.git
git@example.com:o/r.git|example.com:o/r.git
/srv/git/r.git|/srv/git/r.git
https://example.com/o/r@v2|https://example.com/o/r@v2
EOF
	! grep -rq -e user:secret -e tok123@ "$S" || fail "userinfo reached the state root"
}

t_encoding() {
	py '
import os, sys
os.makedirs(os.path.join(sys.argv[1], "enc", "x \x27\"%\\é日"))
' "$C"
	for d in "$C"/enc/*; do :; done
	got=$(facts_of "$d" | sed -n 's/^ME-Project-Root: //p')
	eq "$got" "$(pct_oracle "$d")" "encoded root"
	case $got in *"/x%20'%22%25%5C%C3%A9%E6%97%A5") ;; *) fail "fixed suffix missing: $got" ;; esac
}

t_newline() {
	py 'import os, sys; os.makedirs(os.path.join(sys.argv[1], "nl", "a\nb"))' "$C"
	for d in "$C"/nl/*; do :; done
	DEV=/x/dev
	eq "$(facts_of "$d")" "" "facts for a path with a line feed"
	eq "$(count)" 1 "events"
}

# A project directory outside git is sent as its physical path, like git's own top levels: one path space for the
# root and the dev root (ADR-0020 §3).
t_facts_physical() {
	mkdir -p "$C/real/plain" "$C/real/parent"
	ln -s "$C/real/plain" "$C/plainlink"
	eq "$(facts_of "$C/plainlink")" "ME-Project-Root: $(pct_oracle "$C/real/plain")" "non-git root through a symlink"
	mkrepo "$C/real/parent/r"
	ln -s "$C/real/parent" "$C/parentlink"
	eq "$(facts_of "$C/parentlink/r")" "ME-Project-Root: $(pct_oracle "$C/real/parent/r")
ME-Project-Branch: main" "git root under a symlinked parent"
}

# A physical path that ends in a line feed is refused like any path with one: command substitution would strip it and
# file the project under another directory's key. The link names carry no line feed, so only the resolution sees it.
t_facts_physical_newline() {
	token
	py 'import os, sys; os.makedirs(os.path.join(sys.argv[1], "p\n")); os.makedirs(os.path.join(sys.argv[1], "q\n"))' "$C"
	mkdir -p "$C/p"
	ln -s "$C/p$NL" "$C/plink"
	eq "$(facts_of "$C/plink")" "" "non-git root whose physical path ends in a line feed"
	mkrepo "$C/q$NL/r"
	ln -s "$C/q$NL" "$C/qlink"
	eq "$(facts_of "$C/qlink/r")" "" "git root under a parent whose physical path ends in a line feed"
	eq "$(helper_facts "$C/plink")" "" "helper facts, non-git"
	eq "$(helper_facts "$C/qlink/r")" "" "helper facts, git"
}

t_facts_relative() {
	mkdir -p "$C/rel"
	eq "$(cd "$C" && facts_of rel)" "" "facts for a relative project directory"
	eq "$(count)" 1 "events"
}

t_dev_root() {
	mkdir "$C/plain"
	DEV=/x/dev
	case $(facts_of "$C/plain") in *"ME-Project-Dev-Root: /x/dev"*) ;; *) fail "valid dev root not sent" ;; esac
	for bad in '' '${user_config.dev_root}' rel/x '/a b' '/a%b' '/a"b'; do
		DEV=$bad
		case $(facts_of "$C/plain") in *Dev-Root*) fail "dev root [$bad] sent" ;; esac
	done
}

t_no_git() {
	mkrepo "$C/r"
	rm "$RB/git"
	eq "$(facts_of "$C/r")" "ME-Project-Root: $(pct_oracle "$C/r")" "facts without git"
}

t_facts_unborn() {
	git init -q -b main "$C/r"
	eq "$(facts_of "$C/r")" "ME-Project-Root: $(pct_oracle "$C/r")
ME-Project-Branch: main" "unborn facts"
}

t_facts_layouts() {
	main=$C/$(printf 'mt x %s"\303\251' "'")
	git init -q -b main --separate-git-dir "$C/gd" "$main"
	git -C "$main" commit -q --allow-empty -m init
	git -C "$main" worktree add -q -b lw "$C/lw"
	eq "$(facts_of "$main" | sed -n 1p)" "ME-Project-Root: $(pct_oracle "$main")" "separate git dir, main tree"
	eq "$(facts_of "$C/lw" | sed -n 1p)" "ME-Project-Root: $(pct_oracle "$C/lw")" "separate git dir, linked worktree"
	mkrepo "$C/sub"
	mkrepo "$C/super"
	git -C "$C/super" -c protocol.file.allow=always submodule add -q "$C/sub" sm 2>/dev/null
	eq "$(facts_of "$C/super/sm" | sed -n 1p)" "ME-Project-Root: $(pct_oracle "$C/super/sm")" "submodule checkout"
	mkdir -p "$C/gds/p"
	git init -q -b main --separate-git-dir "$C/gds/p/.git" "$C/m2"
	git -C "$C/m2" commit -q --allow-empty -m init
	git -C "$C/m2" worktree add -q -b lw2 "$C/lw2"
	eq "$(facts_of "$C/lw2" | sed -n 1p)" "ME-Project-Root: $(pct_oracle "$C/gds/p")" "separate git dir named .git, linked worktree"
}

# ---------------------------------------------------------------- item 5: delivery

# stub_start NAME [PROGRAM]: start tests/stub_server.py, or tests/PROGRAM, in $C/NAME (its files steer it), with the token check
# on; prints the port.
stub_start() {
	mkdir -p "$C/$1"
	printf '%s' "$TOKV" >"$C/$1/token"
	python3 -I "$HERE/${2-stub_server.py}" "$C/$1" </dev/null >/dev/null 2>&1 &
	printf '%s\n' "$!" >"$C/$1.pid"
	_i=0
	while [ ! -s "$C/$1/port" ]; do
		_i=$((_i + 1))
		[ "$_i" -lt 50 ] || fail "stub $1 did not start"
		sleep 0.1
	done
	cat "$C/$1/port"
}

stub_lines() {
	if [ -f "$C/$1/log" ]; then wc -l <"$C/$1/log" | tr -d ' '; else echo 0; fi
}

calls() {
	_n=0
	for _c in "$FAKE_CURL_DIR"/calls/*; do
		[ -d "$_c" ] && _n=$((_n + 1))
	done
	printf '%s\n' "$_n"
}

reset_outbox() {
	settle
	rm -rf "$O" "$FAKE_CURL_DIR" "$TOKF"
	mkdir -p "$FAKE_CURL_DIR"
}

# queue BODY...: one capture per body, with no token so that the detached flushes hold, then settle.
queue() {
	for _b; do
		printf '%s' "$_b" >"$C/in"
		hook capture <"$C/in"
	done
	settle
}

# backdate: give every queued event an order key ten minutes old, as an event the queue has held that long. The session
# start counts only those.
backdate() {
	_old=$(($(date +%s) - 600))
	for _e in "$O"/[0-9]*; do
		[ -d "$_e" ] || continue
		_b=${_e##*/}
		mv "$_e" "$O/$_old-${_b#*-}"
	done
}

t_status_classes() {
	for code in 204 400 409 413 422 408 429 500 502 503 504 000 401 403 200 201 202 302 307 404 405 410 418; do
		reset_outbox
		queue A B
		token
		printf '%s\n204\n' "$code" >"$FAKE_CURL_DIR/plan"
		flush_fg
		case $code in
		204) want="0 0 2" ;;
		400 | 409 | 413 | 422) want="0 1 2" ;;
		*) want="2 0 1" ;;
		esac
		eq "$(count) $(count "$O/rejected") $(calls)" "$want" "queued, parked and calls after $code"
		[ "$code" = 204 ] || [ "$(calls)" -eq 1 ] || [ "$(cat "$O/rejected"/*/body)" = A ] || fail "$code parked the wrong event"
		rm -rf "$FAKE_CURL_DIR"/calls "$FAKE_CURL_DIR/plan"
		flush_fg
		eq "$(count)" 0 "queue after a 204 flush following $code"
		for k in 1 2; do
			[ -f "$FAKE_CURL_DIR/calls/$k/body" ] || break
			case $code in 400 | 409 | 413 | 422) ;; *) eq "$(cat "$FAKE_CURL_DIR/calls/$k/body")" "$([ $k = 1 ] && echo A || echo B)" "delivery order after $code" ;; esac
		done
	done
}

t_curl_exit() {
	queue A
	token
	printf '204/18\n' >"$FAKE_CURL_DIR/plan"
	flush_fg
	eq "$(count) $(calls)" "1 1" "a 204 with a curl error"
}

t_queue_while_failing() {
	queue A B C
	token
	printf '000\n' >"$FAKE_CURL_DIR/plan"
	flush_fg
	eq "$(count) $(calls)" "3 1" "queued while curl fails"
	printf '204\n' >"$FAKE_CURL_DIR/plan"
	flush_fg
	eq "$(count) $(calls)" "0 4" "after success"
	eq "$(cat "$FAKE_CURL_DIR/calls/2/body")$(cat "$FAKE_CURL_DIR/calls/3/body")$(cat "$FAKE_CURL_DIR/calls/4/body")" ABC "order"
}

t_no_token() {
	queue A
	flush_fg
	eq "$(count) $(calls)" "1 0" "without a token file"
	token
	flush_fg
	eq "$(count) $(calls)" "0 1" "once the token exists"
}

t_token_channel() {
	queue A
	id=$(events)
	cp -R "$O/$id" "$C/queued"
	token
	flush_fg
	c=$FAKE_CURL_DIR/calls/1
	printf 'Authorization: Bearer %s\n' "$TOKV" >"$C/want-auth"
	cmp "$C/want-auth" "$c/stdin" || fail "curl stdin is not the Authorization line"
	cmp "$C/queued/headers" "$c/headers" && cmp "$C/queued/body" "$c/body" || fail "curl did not get the queued files"
	! grep -rq "$TOKV" "$FAKE_CURL_DIR"/calls/*/argv "$S" || fail "the token reached an argv or the state root"
	eq "$(sed -n 1p "$c/argv")" -q "curl's first argument"
	for want in -g --noproxy -H @- --connect-timeout 5 --speed-limit 8192 --speed-time 60; do
		grep -qx -e "$want" "$c/argv" || fail "argv lacks $want"
	done
	grep -qx '\*' "$c/argv" || fail "argv lacks the --noproxy value"
	! grep -qx -e -L -e --location -e --max-time -e -m "$c/argv" || fail "argv follows redirects or bounds total time"
	eq "$(tail -n 1 "$c/argv")" "$URL/lifecycle/events" "url"
}

t_token_forms() {
	queue A
	mkdir -p "${TOKF%/*}"
	printf '%s' "$TOKV" >"$TOKF"
	flush_fg
	printf 'Authorization: Bearer %s\n' "$TOKV" >"$C/want-auth"
	cmp "$C/want-auth" "$FAKE_CURL_DIR/calls/1/stdin" || fail "a token file without its line feed"
	rm -f "$TOKF"
	queue B
	: >"$TOKF"
	flush_fg
	eq "$(count) $(calls)" "1 1" "an empty token file holds"
	printf '\n' >"$TOKF"
	flush_fg
	eq "$(count) $(calls)" "1 1" "a token file holding only a line feed holds"
}

t_endpoint_update_fail() {
	token
	printf '000\n' >"$FAKE_CURL_DIR/plan"
	hook capture <"$C/in"
	settle
	wrap mv 'case $1 in *.endpoint) exit 1 ;; esac'
	rm -rf "$FAKE_CURL_DIR/calls"
	hook capture https://example.com/new <"$C/in"
	settle
	[ ! -e "$O/endpoint" ] || fail "the old endpoint survived a failed update"
	flush_fg
	eq "$(count) $(calls)" "2 0" "no request without an endpoint"
}

t_endpoint_changed_mid_flush() {
	queue A B C
	token
	printf 'rm -f "%s/endpoint"\n' "$O" >"$FAKE_CURL_DIR/oncall.1"
	flush_fg
	eq "$(count) $(calls)" "2 1" "after the endpoint vanished mid-flush"
	printf 'http://127.0.0.1:9\n' >"$O/endpoint"
	rm -rf "$FAKE_CURL_DIR"/calls "$FAKE_CURL_DIR"/oncall.1
	printf 'printf "https://example.com/other\\n" >"%s/endpoint"\n' "$O" >"$FAKE_CURL_DIR/oncall.1"
	flush_fg
	eq "$(count) $(calls)" "1 1" "after the endpoint changed mid-flush"
}

t_parked_kept() {
	queue A
	token
	printf '422\n' >"$FAKE_CURL_DIR/plan"
	flush_fg
	eq "$(count "$O/rejected")" 1 "parked"
	out=$(find "$O/rejected" -type f ! -perm 600)
	[ -z "$out" ] || fail "parked files not 0600: $out"
	printf '204\n' >"$FAKE_CURL_DIR/plan"
	flush_fg
	eq "$(count "$O/rejected") $(calls)" "1 1" "a parked event is not sent again"
}

t_park_heals() {
	queue A
	token
	rm -rf "$O/rejected"
	printf '400\n' >"$FAKE_CURL_DIR/plan"
	flush_fg
	id=$(events "$O/rejected")
	[ -f "$O/rejected/$id/body" ] && [ -f "$O/rejected/$id/headers" ] || fail "the park did not land as rejected/<id>"
}

t_detached() {
	token
	printf 'block\n' >"$FAKE_CURL_DIR/plan"
	t0=$(date +%s)
	out=$(CLAUDE_PLUGIN_OPTION_ME_URL=$URL PATH=$RB /bin/sh "$HB" capture <"$C/in")
	t1=$(date +%s)
	: >"$FAKE_CURL_DIR/release"
	eq "$out" "" "capture output"
	[ $((t1 - t0)) -le 2 ] || fail "capture took $((t1 - t0)) s while its flush blocked"
	settle
}

t_real_curl() {
	rm "$RB/curl"
	ln -s "$(command -v curl)" "$RB/curl"
	port=$(stub_start stub)
	URL=http://127.0.0.1:$port
	printf 503 >"$C/stub/status"
	token
	hook capture <"$C/in"
	settle
	id=$(events)
	cp -R "$O/$id" "$C/queued"
	printf 204 >"$C/stub/status"
	flush_fg
	eq "$(count)" 0 "queue"
	n=$(stub_lines stub)
	cmp "$C/queued/body" "$C/stub/req/$n.body" || fail "body differs"
	while IFS= read -r l; do
		grep -qxF "$l" "$C/stub/req/$n.headers" || grep -qxF "$l$(printf '\r')" "$C/stub/req/$n.headers" || fail "header [$l] not sent"
	done <"$C/queued/headers"
	grep -q "^Authorization: Bearer $TOKV" "$C/stub/req/$n.headers" || fail "no Authorization"
}

t_redirect() {
	rm "$RB/curl"
	ln -s "$(command -v curl)" "$RB/curl"
	port=$(stub_start stub)
	URL=http://127.0.0.1:$port
	printf 307 >"$C/stub/status"
	printf 'location\n' >"$HOME/.curlrc"
	queue A
	token
	flush_fg
	eq "$(stub_lines stub) $(count)" "1 1" "requests and queue after a 307"
}

t_proxy_bypassed() {
	rm "$RB/curl"
	ln -s "$(command -v curl)" "$RB/curl"
	port=$(stub_start stub)
	pport=$(stub_start proxy)
	URL=http://127.0.0.1:$port
	queue A
	token
	http_proxy=http://127.0.0.1:$pport HTTP_PROXY=http://127.0.0.1:$pport ALL_PROXY=http://127.0.0.1:$pport
	export http_proxy HTTP_PROXY ALL_PROXY
	flush_fg
	eq "$(stub_lines stub) $(stub_lines proxy) $(count)" "1 0 0" "server, proxy, queue"
}

t_no_curl() {
	rm "$RB/curl"
	token
	hook capture <"$C/in"
	settle
	eq "$(count)" 1 "events without curl"
}

# ---------------------------------------------------------------- an event the server never answers (#1363)

probes() {
	_n=0
	for _c in "$FAKE_CURL_DIR"/probes/*; do
		[ -d "$_c" ] && _n=$((_n + 1))
	done
	printf '%s\n' "$_n"
}

# unwrap NAME...: undo wrap.
unwrap() {
	for _u; do ln -sf "$(command -v "$_u")" "$RB/$_u"; done
}

# clock_stub: from here on `date +%s` prints NOW_S; later SECONDS moves it.
clock_stub() {
	NOW_S=$(date +%s)
	printf '%s\n' "$NOW_S" >"$C/clock"
	wrap date 'case "$*" in +%s) exec /bin/cat "'"$C"'/clock" ;; esac'
}

later() {
	NOW_S=$((NOW_S + $1))
	printf '%s\n' "$NOW_S" >"$C/clock"
}

# flushes N: N flushes, each a minute after the last.
flushes() {
	_f=0
	while [ "$_f" -lt "$1" ]; do
		later 60
		flush_fg
		_f=$((_f + 1))
	done
}

# plan CODE N [CODE N ...]: the answers to the events sent, in order; the last repeats.
plan() {
	while [ $# -gt 0 ]; do
		_i=0
		while [ "$_i" -lt "$2" ]; do
			printf '%s\n' "$1"
			_i=$((_i + 1))
		done
		shift 2
	done >"$FAKE_CURL_DIR/plan"
}

sent() {
	cat "$FAKE_CURL_DIR/calls/$1/body"
}

# unanswered_case BODY...: a fresh queue, a token and a clock.
unanswered_case() {
	unwrap date mv rm
	reset_outbox
	queue "$@"
	token
	clock_stub
}

t_unanswered_parked() {
	for code in 000 408 502 504; do
		unanswered_case A B D
		cp -R "$O/$(events | head -n 1)" "$C/first.$code"
		plan "$code" 6 204 1
		flushes 5
		eq "$(count) $(count "$O/rejected") $(calls) $(probes)" "3 0 5 4" "after five failures ($code)"
		flushes 1
		eq "$(count) $(count "$O/rejected") $(calls) $(probes)" "0 1 8 5" "after the sixth ($code)"
		eq "$(sent 1)$(sent 6) $(sent 7)$(sent 8)" "AA BD" "delivery order ($code)"
		id=$(events "$O/rejected")
		cmp "$O/rejected/$id/body" "$C/first.$code/body" && cmp "$O/rejected/$id/headers" "$C/first.$code/headers" || fail "the parked event changed"
		eq "$(ls "$O/rejected/$id" | tr '\n' ' ')" "body headers " "the parked event's files"
		[ ! -e "$O/head" ] || fail "the line outlived its event"
	done
	unwrap date
	hook session-start <"$C/in"
	settle
	grep -qx 'ME-Outbox-Parked: 1' "$FAKE_CURL_DIR/ctx/1/headers" || fail "the next session start does not count it"
}

t_unanswered_two() {
	for code in 000 504; do
		unanswered_case A B D
		mkdir -p "$C/before.$code"
		cp -R "$O"/[0-9]* "$C/before.$code/"
		plan "$code" 12 204 1
		flushes 11
		eq "$(count) $(count "$O/rejected") $(calls)" "0 2 13" "two such events in a row ($code)"
		eq "$(sent 13)" D "the event behind them ($code)"
		for id in $(events "$O/rejected"); do
			cmp "$O/rejected/$id/body" "$C/before.$code/$id/body" && cmp "$O/rejected/$id/headers" "$C/before.$code/$id/headers" || fail "a parked event changed ($code)"
		done
	done
}

t_unanswered_server_dies() {
	for code in 000 502 504; do
		unanswered_case A B
		plan "$code" 6 204 1
		i=0
		while [ "$i" -lt 5 ]; do
			printf '%s\n400\n' "$code"
			i=$((i + 1))
		done >"$FAKE_CURL_DIR/probe.plan"
		flush_fg
		i=1
		while [ "$i" -lt 6 ]; do
			later 60
			flush_fg
			eq "$(calls)" "$i" "nothing is sent while the server is down ($code)"
			later 10
			flush_fg
			i=$((i + 1))
		done
		eq "$(count) $(count "$O/rejected") $(calls)" "0 1 7" "an event the server dies on ($code)"
	done
}

t_unanswered_outage() {
	unanswered_case A B D
	plan 000 1 204 1
	printf '000\n' >"$FAKE_CURL_DIR/probe.plan"
	flushes 20
	eq "$(count) $(count "$O/rejected") $(calls) $(probes)" "3 0 1 19" "in an outage"
	printf '400\n' >"$FAKE_CURL_DIR/probe.plan"
	flushes 1
	eq "$(count) $(count "$O/rejected") $(sent 2)$(sent 3)$(sent 4)" "0 0 ABD" "after it, in order"
}

t_unanswered_store_refuses() {
	for code in 503 500 429; do
		unanswered_case A B
		plan 000 1 "$code" 20 204 1
		flushes 21
		eq "$(count) $(count "$O/rejected") $(calls)" "2 0 21" "a server that answers $code"
		case $(cat "$O/head") in *" 0 "*) ;; *) fail "$code counted: $(cat "$O/head")" ;; esac
		flushes 1
		eq "$(count) $(count "$O/rejected")" "0 0" "after $code"
		unanswered_case A B
		plan "$code" 20 204 1
		flushes 20
		eq "$(count) $(count "$O/rejected") $(calls) $(probes)" "2 0 20 0" "a server that answers $code from the start"
		[ ! -e "$O/head" ] || fail "$code was written down"
	done
}

t_unanswered_once_a_minute() {
	unanswered_case A B
	plan 000 6 204 1
	flush_fg
	flush_fg
	eq "$(calls) $(probes)" "2 1" "the second try does not wait"
	i=0
	while [ "$i" -lt 30 ]; do
		later 1
		flush_fg
		i=$((i + 1))
	done
	eq "$(calls) $(probes)" "2 1" "thirty flushes within a minute"
	later -1000
	flush_fg
	eq "$(calls)" 3 "after the clock was set back"
	case $(cat "$O/head") in *" 2 $NOW_S") ;; *) fail "want a count of 2 at $NOW_S, got $(cat "$O/head")" ;; esac
	later 100000
	flush_fg
	eq "$(calls)" 4 "after the clock jumped forward"
	case $(cat "$O/head") in *" 3 $NOW_S") ;; *) fail "want a count of 3 at $NOW_S, got $(cat "$O/head")" ;; esac
}

t_unanswered_then_answered() {
	for tries in 1 2 5; do
		unanswered_case A B
		plan 000 "$tries" 204 1
		flushes $((tries + 1))
		eq "$(count) $(count "$O/rejected")" "0 0" "answered after $tries failures"
		[ ! -e "$O/head" ] || fail "the line outlived its event"
	done
	unanswered_case A
	plan 000 1 422 1
	flushes 2
	eq "$(count) $(count "$O/rejected")" "0 1" "refused after a failure"
	[ ! -e "$O/head" ] || fail "the line outlived a refused event"
}

t_unanswered_holds() {
	for code in 401 404; do
		unanswered_case A B
		plan 000 1
		flush_fg
		cp "$O/head" "$C/head.before"
		printf '%s\n' "$code" >"$FAKE_CURL_DIR/probe.plan"
		flushes 5
		eq "$(count) $(calls)" "2 1" "the empty request got $code"
		printf '400\n' >"$FAKE_CURL_DIR/probe.plan"
		plan 000 1 "$code" 1
		flushes 5
		eq "$(count) $(count "$O/rejected") $(calls)" "2 0 6" "the event got $code"
		cmp "$C/head.before" "$O/head" || fail "$code changed the count"
	done
}

t_unanswered_replayed() {
	unanswered_case A B
	plan 000 6 204 1 000 1
	flushes 6
	id=$(events "$O/rejected")
	mv "$O/rejected/$id" "$O/$id"
	flushes 1
	eq "$(count) $(cat "$O/head")" "1 $id 0 $NOW_S" "an event moved back starts from nothing"
}

t_unanswered_bad_line() {
	unanswered_case A
	id=$(events)
	plan 000 1
	n=0
	for line in "" "$id" "$id 5 1" "$id 1" "$id 1 08" "$id 1 x" "$id 1 2 3" "$id  1 2" "1-000000-1 4 1" "$id 1 99999999999999999999"; do
		n=$((n + 1))
		printf '%s\n' "$line" >"$O/head"
		flush_fg
		eq "$(calls) $(probes)" "$n 0" "[$line] names no failed event"
		eq "$(cat "$O/head")" "$id 0 $NOW_S" "after [$line]"
	done
}

# A kill around each write of the line, and between its deletion and the event's departure.
t_unanswered_killed() {
	for at in "before 1" "before 2" "after 1" "after 2" "deleted 6"; do
		tries=${at#* }
		unanswered_case A B
		plan 000 6 204 1
		flushes $((tries - 1))
		case $at in
		before*) wrap mv 'case "$1" in */tmp/*.head) kill -9 "$PPID"; exit 1 ;; esac' ;;
		after*) wrap mv 'case "$1" in */tmp/*.head) /bin/mv "$@"; kill -9 "$PPID"; exit 1 ;; esac' ;;
		deleted*) wrap rm 'case "$2" in */outbox/head) /bin/rm -f "${2:?}"; kill -9 "$PPID"; exit 1 ;; esac' ;;
		esac
		flushes 1
		eq "$(count) $(count "$O/rejected") $(calls)" "2 0 $tries" "a flush killed at its line ($at)"
		unwrap mv rm
		flushes 8
		eq "$(count)" 0 "the next flushes ($at)"
		eq "$(count "$O/rejected")" "$([ "$at" = "after 1" ] || [ "$at" = "after 2" ] && echo 1 || echo 0)" "parked ($at)"
	done
}

t_unanswered_displaced() {
	for tries in 1 5; do
		unanswered_case A
		plan 000 1
		flushes "$tries"
		cp "$O/head" "$C/head.before"
		printf 'printf "1 1\\n" >"%s/lock/owner"\n' "$O" >"$FAKE_CURL_DIR/oncall.$((tries + 1))"
		flushes 1
		eq "$(calls) $(count) $(count "$O/rejected")" "$((tries + 1)) 1 0" "after the lock was lost at try $((tries + 1))"
		cmp "$C/head.before" "$O/head" || fail "a flusher that lost its lock wrote the count"
	done
}

t_unanswered_line_stays() {
	for last in 000 204 422; do
		unanswered_case A
		plan 000 5 "$last" 1
		flushes 5
		wrap rm 'case "$2" in */outbox/head) exit 1 ;; esac'
		flushes 1
		eq "$(count) $(count "$O/rejected")" "1 0" "an event whose line cannot be deleted stays ($last)"
		unwrap rm
		flushes 1
		eq "$(count)" 0 "it leaves with its line ($last)"
		[ ! -e "$O/head" ] || fail "the line outlived its event"
	done
}

t_unanswered_probe_request() {
	queue A
	token
	plan 000 1
	flush_fg
	flush_fg
	p=$FAKE_CURL_DIR/probes/1
	printf 'Authorization: Bearer %s\n' "$TOKV" >"$C/want-auth"
	cmp "$C/want-auth" "$p/stdin" || fail "curl stdin is not the Authorization line"
	! grep -rq "$TOKV" "$FAKE_CURL_DIR"/probes/*/argv "$S" || fail "the token reached an argv or the state root"
	eq "$(sed -n 1p "$p/argv")" -q "curl's first argument"
	eq "$(tail -n 1 "$p/argv")" "$URL/lifecycle/events" "url"
	for want in --noproxy --connect-timeout 5 --speed-limit 8192 --speed-time 60; do
		grep -qx -e "$want" "$p/argv" || fail "argv lacks $want"
	done
	unwrap curl
	port=$(stub_start stub)
	printf 'http://127.0.0.1:%s\n' "$port" >"$O/endpoint"
	: >"$O/head"
	printf 504 >"$C/stub/status"
	flush_fg
	printf 204 >"$C/stub/status"
	flush_fg
	eq "$(count) $(stub_lines stub) $(cat "$C/stub/probes")" "0 2 0" "queue, events, and the empty request's bytes, with the real curl"
}

# ---------------------------------------------------------------- item 6: one flusher, stale locks, pruning

live_pid() {
	sleep 300 </dev/null >/dev/null 2>&1 &
	printf '%s\n' "$!" >>"$C/live.pids"
	LIVE=$!
}

dead_pid() {
	sh -c 'exit 0' &
	DEAD=$!
	wait "$DEAD"
}

# mklock PID STAMP [DIR]: a whole lock of another flusher.
mklock() {
	mkdir -p "${3-$O/lock}"
	printf '%s %s\n' "$1" "$2" >"${3-$O/lock}/owner"
}

kill_live() {
	[ -f "$C/live.pids" ] && kill $(cat "$C/live.pids") 2>/dev/null
	return 0
}

t_lock_live() {
	queue A
	token
	live_pid
	for age in 0 3590; do
		st=$(($(date +%s) - age))
		mklock "$LIVE" "$st"
		cp "$O/lock/owner" "$C/owner.before"
		flush_fg
		eq "$(calls)" 0 "calls with a live lock (stamp $st)"
		cmp "$C/owner.before" "$O/lock/owner" || fail "a live lock's record changed"
	done
	kill_live
}

t_lock_dead() {
	queue A
	token
	dead_pid
	mklock "$DEAD" "$(date +%s)"
	flush_fg
	eq "$(count) $(calls)" "0 1" "after a dead flusher's lock"
	[ ! -e "$O/lock" ] || fail "lock left behind"
}

t_lock_age() {
	queue A
	token
	live_pid
	mklock "$LIVE" $(($(date +%s) - 3601))
	flush_fg
	eq "$(count) $(calls)" "0 1" "after an hour-old lock"
	kill_live
}

t_lock_unreadable() {
	live_pid
	n=0
	for kind in empty missing malformed; do
		rm -f "$TOKF"
		queue A
		token
		mkdir -p "$O/lock"
		case $kind in
		empty) : >"$O/lock/owner" ;;
		missing) rm -f "$O/lock/owner" ;;
		malformed) printf '%s x\n' "$LIVE" >"$O/lock/owner" ;;
		esac
		flush_fg
		n=$((n + 1))
		eq "$(count) $(calls)" "0 $n" "the flush broke a lock with a $kind owner record"
	done
	kill_live
}

t_lock_stamp() {
	queue A
	token
	live_pid
	mklock "$LIVE" $(($(date +%s) - 7200))
	printf '%s\n' "$(date +%s)" >"$O/lock/$LIVE.stamp"
	flush_fg
	eq "$(calls)" 0 "a renewed live lock is not stale"
	kill_live
}

t_lock_killed() {
	queue A
	token
	printf 'block\n' >"$FAKE_CURL_DIR/plan"
	PATH=$RB /bin/sh "$HB" flush </dev/null >/dev/null 2>&1 &
	f=$!
	i=0
	while [ ! -s "$FAKE_CURL_DIR/calls/1/pid" ]; do
		i=$((i + 1))
		[ "$i" -lt 100 ] || fail "the flusher made no call"
		sleep 0.1
	done
	kill -9 "$f" "$(cat "$FAKE_CURL_DIR/calls/1/pid")" 2>/dev/null
	wait "$f" 2>/dev/null
	[ -d "$O/lock" ] || fail "the killed flusher left no lock"
	printf '204\n' >"$FAKE_CURL_DIR/plan"
	flush_fg
	eq "$(count) $(calls)" "0 2" "after a killed flusher"
}

t_lock_broken_stops() {
	queue A B C
	token
	printf 'printf "1 1\\n" >"%s/lock/owner"\n' "$O" >"$FAKE_CURL_DIR/oncall.1"
	flush_fg
	eq "$(calls)" 1 "calls after the lock was taken over"
}

t_lock_steal() {
	queue A B
	token
	dead_pid
	mklock "$DEAD" "$(date +%s)"
	live_pid
	wrap mv 'case "$1" in */outbox/lock) case "$2" in *.stale) rm -rf "$1"; mkdir -p "$1.x"; printf "'"$LIVE"' 1\n" >"$1.x/owner"; /bin/mv "$1.x" "$1" ;; esac ;; esac'
	flush_fg
	eq "$(count) $(calls)" "0 2" "the breaker delivers"
	! grep -q "^$LIVE " "$O/lock/owner" 2>/dev/null || fail "X still holds a lock"
	kill_live
}

t_renew_race() {
	queue A B C
	token
	live_pid
	wrap mv 'case "$1" in *.stamp) l=${2%/*}; [ -e "'"$C"'/swapped" ] || { : >"'"$C"'/swapped"; rm -rf "$l"; mkdir -p "$l.y"; printf "'"$LIVE"' 9999999999\n" >"$l.y/owner"; /bin/mv "$l.y" "$l"; /bin/cp "$l/owner" "'"$C"'/y.owner"; } ;; esac'
	flush_fg
	cmp "$C/y.owner" "$O/lock/owner" || fail "Y's record changed"
	eq "$(calls)" 1 "requests by the displaced flusher"
	kill_live
}

t_release_race() {
	queue A
	token
	live_pid
	wrap rm 'case "$2" in */outbox/lock) [ -e "'"$C"'/swapped" ] || { : >"'"$C"'/swapped"; /bin/rm -rf "$2"; mkdir -p "$2"; printf "'"$LIVE"' 9999999999\n" >"$2/owner"; } ;; esac'
	flush_fg
	eq "$(count) $(calls)" "0 1" "first flush"
	[ ! -e "$O/lock" ] || fail "lock left"
	kill_live
	rm -f "$RB/rm"
	ln -s "$(command -v rm)" "$RB/rm"
	rm -f "$TOKF"
	queue B
	token
	flush_fg
	eq "$(count)" 0 "a later flush delivers what remains"
}

t_second_look() {
	queue A
	token
	cp -R "$O/$(events)" "$C/proto"
	wrap rm 'case "$2" in */outbox/lock) [ -e "'"$C"'/published" ] || { : >"'"$C"'/published"; /bin/cp -R "'"$C"'/proto" "'"$O"'/9999999999-000000-1"; } ;; esac'
	flush_fg
	eq "$(count) $(calls)" "0 2" "an event published during the release"
}

t_no_second_look() {
	queue A
	token
	cp -R "$O/$(events)" "$C/proto"
	printf '503\n' >"$FAKE_CURL_DIR/plan"
	printf 'cp -R "%s/proto" "%s/9999999999-000000-1"\n' "$C" "$O" >"$FAKE_CURL_DIR/oncall.1"
	flush_fg
	eq "$(count) $(calls)" "2 1" "after a retry"
}

t_simultaneous() {
	token
	i=0
	while [ "$i" -lt 20 ]; do
		printf 'body %s' "$i" >"$C/in.$i"
		CLAUDE_PLUGIN_OPTION_ME_URL=$URL PATH=$RB /bin/sh "$HB" capture <"$C/in.$i" >/dev/null 2>&1 &
		i=$((i + 1))
	done
	wait
	settle
	eq "$(count)" 0 "queue"
	[ ! -e "$FAKE_CURL_DIR/overlap" ] || fail "two requests overlapped"
	py '
import collections, glob, os, sys
ids, bodies = collections.Counter(), set()
for c in [d for d in glob.glob(os.path.join(sys.argv[1], "calls", "*")) if os.path.isdir(d)]:
    h = dict(l.split(": ", 1) for l in open(os.path.join(c, "headers")).read().splitlines())
    ids[h["ME-Event-Id"]] += 1
    bodies.add(open(os.path.join(c, "body")).read())
assert len(ids) == 20 and set(ids.values()) == {1}, ids
assert bodies == {"body %d" % i for i in range(20)}, bodies
seqs = collections.Counter(i.rsplit("-", 1)[0] for i in ids)
assert set(seqs.values()) == {1}, seqs
' "$FAKE_CURL_DIR" || fail "not each event exactly once"
	set -- "$O"/tmp/* "$O"/lock
	for f; do [ ! -e "$f" ] || fail "left behind: $f"; done
}

t_prune() {
	queue A
	token
	live_pid
	mkdir -p "$O/tmp/99999999" "$O/tmp/$LIVE"
	: >"$O/tmp/99999999.me-hook"
	now=$(date +%s)
	: >"$O/seq/$((now - 7200)).0"
	: >"$O/seq/$((now - 10)).0"
	flush_fg
	[ ! -e "$O/tmp/99999999" ] && [ ! -e "$O/tmp/99999999.me-hook" ] || fail "a dead writer's tmp entry stayed"
	[ -d "$O/tmp/$LIVE" ] || fail "a live writer's tmp entry went"
	[ ! -e "$O/seq/$((now - 7200)).0" ] || fail "an old reservation stayed"
	[ -e "$O/seq/$((now - 10)).0" ] || fail "a recent reservation went"
	kill_live
}

# ---------------------------------------------------------------- item 7: stable copy, no-environment flush

t_stable_copy() {
	hook capture <"$C/in"
	settle
	cmp "$HB" "$S/bin/me-hook" || fail "the stable copy differs from the helper"
	out=$(find "$S/bin/me-hook" ! -perm 600)
	[ -z "$out" ] || fail "the stable copy is not 0600"
	printf '# changed\n' >>"$HB"
	hook capture <"$C/in"
	settle
	cmp "$HB" "$S/bin/me-hook" || fail "the stable copy was not refreshed"
	i=0
	while [ "$i" -lt 20 ]; do
		CLAUDE_PLUGIN_OPTION_ME_URL=$URL PATH=$RB /bin/sh "$HB" capture <"$C/in" >/dev/null 2>&1 &
		i=$((i + 1))
	done
	wait
	settle
	cmp "$HB" "$S/bin/me-hook" || fail "the stable copy is not whole after simultaneous hooks"
	set -- "$O"/tmp/*.me-hook
	[ ! -e "$1" ] || fail "a temporary copy is left: $*"
}

t_stable_copy_fails() {
	hook capture <"$C/in"
	settle
	chmod 500 "$S/bin"
	hook capture <"$C/in"
	chmod 700 "$S/bin"
	settle
	eq "$(count)" 2 "events with a read-only bin/"
	rm -rf "$S/bin"
	hook capture <"$C/in"
	settle
	[ -f "$S/bin/me-hook" ] || fail "bin/ was not recreated"
}

watcher_setup() {
	rm "$RB/curl"
	ln -s "$(command -v curl)" "$RB/curl"
	port=$(stub_start stub)
	URL=http://127.0.0.1:$port
	printf 503 >"$C/stub/status"
	token
	hook capture <"$C/in"
	settle
	id=$(events)
	cp -R "$O/$id" "$C/queued"
	printf 204 >"$C/stub/status"
}

watcher_check() {
	eq "$(count)" 0 "queue after the watcher's flush"
	n=$(stub_lines stub)
	eq "$(sed -n "${n}p" "$C/stub/log" | cut -d' ' -f2-)" "204 $id" "the watcher's request"
	cmp "$C/queued/body" "$C/stub/req/$n.body" || fail "body differs"
	grep -q "^Authorization: Bearer $TOKV" "$C/stub/req/$n.headers" || fail "no Authorization"
}

t_watcher_env_i() {
	watcher_setup
	(cd "$HOME" && env -i /bin/sh "$S/bin/me-hook" flush) || fail "the watcher's flush exited $?"
	watcher_check
}

t_watcher_no_plugin() {
	watcher_setup
	rm -rf "$C/plugin"
	(cd "$HOME" && env -i /bin/sh "$S/bin/me-hook" flush) || fail "the watcher's flush exited $?"
	watcher_check
}

t_watcher_path() {
	watcher_setup
	printf '#!/bin/sh\n: >"%s/planted"\n' "$C" >"$HOME/curl"
	chmod 755 "$HOME/curl"
	(cd "$HOME" && env -i /bin/sh "$S/bin/me-hook" flush) || fail "the watcher's flush exited $?"
	[ ! -e "$C/planted" ] || fail "a curl in the working directory ran"
	watcher_check
}

t_no_root() {
	env -i /bin/sh "$HB" flush >"$C/out" 2>"$C/err"
	eq "$?" 1 "flush without a state root"
	eq "$(wc -l <"$C/err" | tr -d ' ')" 1 "stderr lines"
	env -i CLAUDE_PLUGIN_OPTION_ME_URL="$URL" /bin/sh "$HB" capture <"$C/in" >"$C/out" 2>&1 || fail "capture without HOME exited $?"
	[ ! -s "$C/out" ] || fail "capture without HOME printed"
}

# ---------------------------------------------------------------- item 8: the SessionStart line

session_start_out() {
	CLAUDE_PLUGIN_OPTION_ME_URL=$URL PATH=$RB /bin/sh "$HB" session-start <"$C/in" >"$C/out" 2>"$C/err" || fail "session-start exited $?"
}

t_session_start_no_token() {
	session_start_out
	eq "$(cat "$C/out")" '{"systemMessage":"memory: no token file"}' "the line with an empty outbox"
	eq "$(count)" 1 "events"
	settle
	queue A
	backdate
	mkdir -p "$O/rejected/1-000000-1"
	session_start_out
	eq "$(cat "$C/out")" '{"systemMessage":"memory: no token file; outbox 2 queued, 1 parked"}' "the line with counts"
	py 'import json, sys; d = json.load(open(sys.argv[1])); assert list(d) == ["systemMessage"], d' "$C/out" ||
		fail "not a JSON object with systemMessage alone"
	eq "$(count)" 3 "events"
}

t_session_start_empty_token() {
	mkdir -p "${TOKF%/*}"
	: >"$TOKF"
	session_start_out
	eq "$(cat "$C/out")" '{"systemMessage":"memory: no token file"}' "the line with an empty token file"
	printf '\n' >"$TOKF"
	session_start_out
	case $(cat "$C/out") in '{"systemMessage":"memory: no token file'*) ;; *) fail "no line with a token file holding only a line feed" ;; esac
}

t_session_start_token() {
	token
	printf '000\n' >"$FAKE_CURL_DIR/plan"
	session_start_out
	eq "$(wc -l <"$C/out" | tr -d ' ')" 1 "stdout lines"
	py 'import json, sys; d = json.load(open(sys.argv[1])); assert d["systemMessage"].startswith("memory: "), d' "$C/out" ||
		fail "not a JSON object with a systemMessage: $(cat "$C/out")"
	eq "$(count)" 1 "events"
}

# ---------------------------------------------------------------- the context read (#1030)

# ctx_set PLAN [TYPE [BODY]]: a clean outbox and token, and the fake curl's answer to the context read: PLAN is one
# ctx.plan line (NNN, 000 or NNN/E), TYPE the content type it reports, BODY what it writes to the -o file.
ctx_set() {
	reset_outbox
	token
	printf '%s\n' "$1" >"$FAKE_CURL_DIR/ctx.plan"
	[ -z "${2-}" ] || printf '%s' "$2" >"$FAKE_CURL_DIR/ctx.type"
	[ -z "${3-}" ] || printf '%s' "$3" >"$FAKE_CURL_DIR/ctx.out"
}

# ctx_line_is WANT: the hook's one stdout line is WANT, a JSON object with systemMessage alone.
ctx_line_is() {
	eq "$(cat "$C/out")" "$1" "${2-the line}"
	py 'import json, sys; d = json.load(open(sys.argv[1])); assert list(d) == ["systemMessage"], d' "$C/out" ||
		fail "not a JSON object with systemMessage alone: $(cat "$C/out")"
}

CTX_BODY='{"systemMessage":"memory: OK; outbox 0 queued, 0 parked","hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"memory: OK; outbox 0 queued, 0 parked\nRecalled memories follow. \u00e9"}}'

t_context_success() {
	ctx_set 200 application/json "$CTX_BODY"
	session_start_out
	settle
	printf '%s' "$CTX_BODY" >"$C/want"
	cmp "$C/want" "$C/out" || fail "stdout is not the answer byte for byte: $(cat "$C/out")"
	py 'import json, sys; d = json.load(open(sys.argv[1])); assert d["hookSpecificOutput"]["hookEventName"] == "SessionStart"' "$C/out" ||
		fail "stdout is not valid hook output"
	R=$FAKE_CURL_DIR/ctx/1
	eq "$(count "$FAKE_CURL_DIR/ctx")" 1 "context calls"
	# The delivered event's own files are the reference: the flush recorded them as it sent them.
	[ -f "$FAKE_CURL_DIR/calls/1/headers" ] || fail "the event was not delivered"
	{
		cat "$FAKE_CURL_DIR/calls/1/headers"
		printf 'ME-Outbox-Queued: 0\nME-Outbox-Parked: 0\nME-Keep-Block: 1\n'
	} >"$C/want"
	cmp "$C/want" "$R/headers" || fail "the headers are not the event's plus the read's three: $(cat "$R/headers")"
	cmp "$C/in" "$R/body" || fail "the body is not the hook input"
	cmp "$C/in" "$FAKE_CURL_DIR/calls/1/body" || fail "the delivered body is not the hook input"
	eq "$(cat "$R/stdin")" "Authorization: Bearer $TOKV" "stdin"
	! grep -q "$TOKV" "$R/argv" || fail "the token is on the command line"
	for want in --connect-timeout 3 --max-time 4 "http://127.0.0.1:9/lifecycle/context"; do
		grep -qxF -e "$want" "$R/argv" || fail "argv lacks $want"
	done
	for no in -L --location --retry --retry-all-errors; do
		! grep -qxF -e "$no" "$R/argv" || fail "argv holds $no"
	done
	while IFS= read -r l; do
		case $l in *"$O"/[0-9]*) fail "the read names the queued event's files: $l" ;; esac
	done <"$R/argv"
}

t_context_media_type() {
	ctx_set 200 'application/json; charset=utf-8' "$CTX_BODY"
	session_start_out
	printf '%s' "$CTX_BODY" >"$C/want"
	cmp "$C/want" "$C/out" || fail "application/json with a parameter: $(cat "$C/out")"
	ctx_set 200 'Application/JSON' "$CTX_BODY"
	session_start_out
	cmp "$C/want" "$C/out" || fail "Application/JSON: $(cat "$C/out")"
	ctx_set 200 'APPLICATION/JSON' "$CTX_BODY"
	session_start_out
	cmp "$C/want" "$C/out" || fail "APPLICATION/JSON: $(cat "$C/out")"
	ctx_set 200 'application/json   ; charset=utf-8' "$CTX_BODY"
	session_start_out
	cmp "$C/want" "$C/out" || fail "spaces before the parameter: $(cat "$C/out")"
	ctx_set 200 "$(printf 'application/json\t; charset=utf-8')" "$CTX_BODY"
	session_start_out
	cmp "$C/want" "$C/out" || fail "a tab before the parameter: $(cat "$C/out")"
	ctx_set 200 text/plain "$CTX_BODY"
	session_start_out
	ctx_line_is '{"systemMessage":"memory: error 200"}' "text/plain"
	ctx_set 200 '' "$CTX_BODY"
	session_start_out
	ctx_line_is '{"systemMessage":"memory: error 200"}' "an absent type"
	ctx_set 200 ' application/json' "$CTX_BODY"
	session_start_out
	ctx_line_is '{"systemMessage":"memory: error 200"}' "a type with a leading space"
	ctx_set 200 application/json
	session_start_out
	ctx_line_is '{"systemMessage":"memory: error 200"}' "an empty body"
}

t_context_fallbacks() {
	for row in 401:token\ rejected 403:token\ rejected 000/28:unreachable 000/7:unreachable 404:error\ 404 503:error\ 503 \
		302:error\ 302 000:unreachable; do
		ctx_set "${row%%:*}" application/json "$CTX_BODY"
		session_start_out
		ctx_line_is "{\"systemMessage\":\"memory: ${row#*:}\"}" "${row%%:*}"
	done
	# No usable endpoint: the unreachable line, and no call.
	for u in '' ftp://example.com http:// 'http://a b'; do
		ctx_set 200 application/json "$CTX_BODY"
		CLAUDE_PLUGIN_OPTION_ME_URL=$u PATH=$RB /bin/sh "$HB" session-start <"$C/in" >"$C/out" 2>"$C/err" || fail "exited $?"
		ctx_line_is '{"systemMessage":"memory: unreachable"}' "me_url [$u]"
		eq "$(count "$FAKE_CURL_DIR/ctx")" 0 "context calls with me_url [$u]"
	done
	ctx_set 200 application/json "$CTX_BODY"
	env -u CLAUDE_PLUGIN_OPTION_ME_URL PATH="$RB" /bin/sh "$HB" session-start <"$C/in" >"$C/out" 2>"$C/err" || fail "exited $?"
	ctx_line_is '{"systemMessage":"memory: unreachable"}' "an unset me_url"
	eq "$(count "$FAKE_CURL_DIR/ctx")" 0 "context calls with no me_url"
}

# ctx_outbox PLAN Q P: ctx_set PLAN, then Q events queued (the flushes fail, so they stay) and P parked.
ctx_outbox() {
	ctx_set "$1" application/json "$CTX_BODY"
	printf '000\n' >"$FAKE_CURL_DIR/plan"
	_n=0
	while [ "$_n" -lt "$2" ]; do
		queue "e$_n"
		_n=$((_n + 1))
	done
	backdate
	_n=0
	while [ "$_n" -lt "$3" ]; do
		mkdir -p "$O/rejected/1-00000$_n-1"
		_n=$((_n + 1))
	done
}

t_context_counts() {
	ctx_outbox 401 2 1
	session_start_out
	R=$FAKE_CURL_DIR/ctx/1
	grep -qxF 'ME-Outbox-Queued: 2' "$R/headers" || fail "queued count: $(cat "$R/headers")"
	grep -qxF 'ME-Outbox-Parked: 1' "$R/headers" || fail "parked count: $(cat "$R/headers")"
	eq "$(grep -c '^ME-Outbox-' "$R/headers")" 2 "count headers"
	ctx_line_is '{"systemMessage":"memory: token rejected; outbox 2 queued, 1 parked"}' "401 with counts"
	for row in 000/28:unreachable 503:error\ 503 404:error\ 404; do
		ctx_outbox "${row%%:*}" 2 1
		session_start_out
		ctx_line_is "{\"systemMessage\":\"memory: ${row#*:}; outbox 2 queued, 1 parked\"}" "${row%%:*} with counts"
	done
	# Both zero: no outbox part, and the headers carry plain zeros.
	ctx_outbox 401 0 0
	session_start_out
	ctx_line_is '{"systemMessage":"memory: token rejected"}' "401 with an empty outbox"
	grep -qxF 'ME-Outbox-Queued: 0' "$FAKE_CURL_DIR/ctx/1/headers" || fail "queued is not 0"
	grep -qxF 'ME-Outbox-Parked: 0' "$FAKE_CURL_DIR/ctx/1/headers" || fail "parked is not 0"
	# The outbox part appears when either count is not zero.
	ctx_outbox 401 0 1
	session_start_out
	ctx_line_is '{"systemMessage":"memory: token rejected; outbox 0 queued, 1 parked"}' "parked alone"
	ctx_outbox 401 1 0
	session_start_out
	ctx_line_is '{"systemMessage":"memory: token rejected; outbox 1 queued, 0 parked"}' "queued alone"
}

# An event queued moments before the start is still being delivered: only one the queue has held for two minutes counts.
t_context_counts_only_stale() {
	ctx_outbox 401 1 0
	queue fresh1 fresh2
	session_start_out
	grep -qxF 'ME-Outbox-Queued: 1' "$FAKE_CURL_DIR/ctx/1/headers" || fail "queued count: $(cat "$FAKE_CURL_DIR/ctx/1/headers")"
	ctx_line_is '{"systemMessage":"memory: token rejected; outbox 1 queued, 0 parked"}' "stale alone counted"
	eq "$(count)" 4 "every event stays queued"
	settle
	ctx_outbox 401 0 0
	queue fresh
	session_start_out
	ctx_line_is '{"systemMessage":"memory: token rejected"}' "a fresh event alone is not reported"
}

t_context_once_and_queued() {
	for plan in 401 000/28 200; do
		ctx_set "$plan" application/json "$CTX_BODY"
		printf '000\n' >"$FAKE_CURL_DIR/plan"
		session_start_out
		settle
		eq "$(count "$FAKE_CURL_DIR/ctx")" 1 "context calls after $plan"
		eq "$(count)" 1 "queued events after $plan"
		cmp "$C/in" "$O/$(events)/body" || fail "the queued event is not the session start"
		printf '204\n' >"$FAKE_CURL_DIR/plan"
		flush_fg
		eq "$(count)" 0 "queue after a flush that delivers, after $plan"
	done
}

t_context_real_timeout() {
	rm "$RB/curl"
	ln -s "$(command -v curl)" "$RB/curl"
	port=$(stub_start stub)
	URL=http://127.0.0.1:$port
	token
	# date +%s has whole seconds (no %N on macOS): the difference of two readings is the elapsed time rounded either way.
	# A read that honours --max-time 4 takes under 5 s, so at most 6 by the readings; one that waited out the stub's
	# 12 s would read 12 or more. The bound sits between them.
	printf '12' >"$C/stub/context.delay"
	t0=$(date +%s)
	session_start_out
	t1=$(date +%s)
	[ $((t1 - t0)) -le 7 ] || fail "the hook took $((t1 - t0)) s with a context route that waits 12 s"
	ctx_line_is '{"systemMessage":"memory: unreachable"}' "a timed-out read"
	settle
	# The same stub, answering at once: the real request carries the headers and the answer is printed as it is.
	rm "$C/stub/context.delay"
	printf '%s' "$CTX_BODY" >"$C/stub/context.body"
	session_start_out
	printf '%s' "$CTX_BODY" >"$C/want"
	cmp "$C/want" "$C/out" || fail "a real answer is not printed as it is: $(cat "$C/out")"
	grep -q '^ME-Outbox-Queued: ' "$C/stub/ctx/2.headers" || fail "the real request lacks the count headers"
	grep -q "^Authorization: Bearer $TOKV" "$C/stub/ctx/2.headers" || fail "the real request lacks the token"
	cmp "$C/in" "$C/stub/ctx/2.body" || fail "the real request's body is not the hook input"
	settle
}

# ms: milliseconds of a clock that only goes on.
ms() {
	py 'import time; print(time.monotonic_ns() // 1000000)'
}

# A healthy server that is slow to connect to, as just after a laptop wakes (#1438): the connection, TLS included, may use 3 s
# of the 4. And the longest wait for a server that takes the connection and then says nothing.
t_context_slow_connection() {
	rm "$RB/curl"
	ln -s "$(command -v curl)" "$RB/curl"
	mkdir "$C/slow"
	openssl req -x509 -newkey rsa:2048 -nodes -keyout "$C/slow/key.pem" -out "$C/slow/cert.pem" -days 2 \
		-subj /CN=localhost -addext subjectAltName=DNS:localhost 2>/dev/null || fail "no certificate"
	CURL_CA_BUNDLE=$C/slow/cert.pem
	export CURL_CA_BUNDLE
	printf '%s' "$CTX_BODY" >"$C/slow/context.body"
	printf 2 >"$C/slow/delay"
	port=$(stub_start slow slow_tls.py)
	URL=https://localhost:$port
	token
	session_start_out
	printf '%s' "$CTX_BODY" >"$C/want"
	cmp "$C/want" "$C/out" || fail "a start whose connection took 2 s shows no memories: $(cat "$C/out")"
	settle
	printf 30 >"$C/slow/delay"
	t0=$(ms)
	session_start_out
	t1=$(ms)
	ctx_line_is '{"systemMessage":"memory: unreachable"}' "a server that says nothing"
	[ $((t1 - t0)) -ge 2900 ] && [ $((t1 - t0)) -lt 4500 ] || fail "waited $((t1 - t0)) ms for a server that says nothing"
	pkill -f "$C/plugin/libexec/me-hook"
}

t_context_no_token() {
	session_start_out
	ctx_line_is '{"systemMessage":"memory: no token file"}'
	[ ! -e "$FAKE_CURL_DIR/ctx" ] || fail "a context call without a token file"
	mkdir -p "${TOKF%/*}"
	: >"$TOKF"
	backdate
	session_start_out
	ctx_line_is '{"systemMessage":"memory: no token file; outbox 1 queued, 0 parked"}' "an empty token file"
	[ ! -e "$FAKE_CURL_DIR/ctx" ] || fail "a context call with an empty token file"
}

# The token is read once: a token file that goes away while the hook publishes its event changes nothing, and the hook
# never prints two objects.
t_context_token_once() {
	ctx_set 200 application/json "$CTX_BODY"
	# The event's own publication is the one mv of a directory named by a pid, after the hook's first look at the token.
	wrap mv 'case $1 in */tmp/[0-9]*.*) ;; */tmp/[0-9]*) rm -f "$HOME/.config/memory-engine/secrets/token" ;; esac'
	session_start_out
	printf '%s' "$CTX_BODY" >"$C/want"
	cmp "$C/want" "$C/out" || fail "not the answer alone: $(cat "$C/out")"
	[ ! -e "$TOKF" ] || fail "the token file was not removed between the reads"
	eq "$(count "$FAKE_CURL_DIR/ctx")" 1 "context calls"
	eq "$(cat "$FAKE_CURL_DIR/ctx/1/stdin")" "Authorization: Bearer $TOKV" "the token of the one read"
}

# No file of the read survives it: the copies hold the event and the answer holds recalled context.
t_context_cleanup() {
	for plan in 200 401 000/28; do
		ctx_set "$plan" application/json "$CTX_BODY"
		session_start_out
		settle
		set -- "$O"/tmp/*.ctx.*
		[ ! -e "$1" ] || fail "files left after $plan: $*"
	done
	# A failed copy of the body: no read is made, the session still gets its line, the event is kept, nothing is left.
	ctx_set 200 application/json "$CTX_BODY"
	printf '000\n' >"$FAKE_CURL_DIR/plan"
	wrap cat 'case $1 in */body) exit 1 ;; esac'
	session_start_out
	settle
	ctx_line_is '{"systemMessage":"memory: unreachable"}' "a failed copy"
	set -- "$O"/tmp/*.ctx.*
	[ ! -e "$1" ] || fail "files left after a failed copy: $*"
	[ ! -e "$FAKE_CURL_DIR/ctx" ] || fail "a context call after a failed copy"
	eq "$(count)" 1 "events after a failed copy"
}

# ---------------------------------------------------------------- the kept block (#1228)

# The answer's second line, as the server sends it (docs/reference/mcp-server.md, A block to keep): every byte that a shell
# or a printf could change.
KEPT=',"hookSpecificOutput":{"additionalContext":"memory: the server gave no usable answer to this start.\n  > \"q\" '"'"'s'"'"' C:\\new\\t 100% %s %d $(id) `id` \u00e9 é日 \u0001 '"$(printf '\177')"' * ~  two","hookEventName":"SessionStart"}}'

# kept_set PLAN SECOND: ctx_set, the answer to the read being the server's JSON object, then the line SECOND.
kept_set() {
	ctx_set "$1" application/json "$CTX_BODY$NL$2"
}

# kept_start DIR: a session start in the project DIR.
kept_start() {
	CLAUDE_PROJECT_DIR=$1
	export CLAUDE_PROJECT_DIR
	session_start_out
	settle
}

# keep DIR: a start in DIR that keeps the block KEPT.
keep() {
	[ -d "$1" ] || mkrepo "$1"
	kept_set 200 "$KEPT"
	kept_start "$1"
}

blocks() {
	set -- "$S"/blocks/*
	if [ -e "$1" ]; then echo $#; else echo 0; fi
}

# age SECONDS: rewrite the start time of every kept block to SECONDS ago.
age() {
	py '
import glob, sys, time
for f in glob.glob(sys.argv[1] + "/blocks/*"):
    head, rest = open(f, "rb").read().split(b" ", 1)
    int(head)
    open(f, "wb").write(b"%d " % (time.time() - int(sys.argv[2])) + rest)
' "$S" "$1"
}

# shown STATE [TAIL]: the hook printed the kept block under STATE, as one JSON object, its text byte for byte.
shown() {
	py '
import json, re, sys
out = open(sys.argv[1], "rb").read()
kept, state, tail = (a.encode("utf-8", "surrogateescape") for a in sys.argv[2:5])
head = rb"\{\"systemMessage\":\"memory: " + re.escape(state) + rb", showing memories of 20\d\d-\d\d-\d\dT\d\d:\d\d:\d\dZ" + re.escape(tail) + rb"\""
m = re.match(head, out)
assert m, out[:200]
assert out[m.end():] == kept + b"\n", out[m.end():]
d = json.loads(out)
assert list(d) == ["systemMessage", "hookSpecificOutput"], list(d)
assert d["hookSpecificOutput"]["hookEventName"] == "SessionStart"
' "$C/out" "$KEPT" "$1" "${2-}" || fail "the kept block is not shown under [$1]: $(cat "$C/out")"
}

t_kept_block_stored() {
	keep "$C/r"
	eq "$(cat "$C/out")" "$CTX_BODY" "the first line alone is printed"
	eq "$(blocks)" 1 "blocks"
	set -- "$S"/blocks/*
	eq "${1##*/}" "$(printf %s "$C/r" | git hash-object --stdin)" "the file's name"
	eq "$(sed -n 2p "$1")" "$KEPT" "the line as sent"
	eq "$(sed -n 1p "$1" | cut -d' ' -f3-)" "$URL ME-Project-Root: $(pct_oracle "$C/r")" "what must match at use"
	out=$(find "$S" \( -type d ! -perm 700 \) -o \( -type f ! -perm 600 \))
	[ -z "$out" ] || fail "wrong modes: $out"
	set -- "$O"/tmp/*
	[ ! -e "$1" ] || fail "files left: $*"
	keep "$C/r"
	eq "$(blocks)" 1 "blocks after a second start"
	keep "$C/r2"
	eq "$(blocks)" 2 "blocks of two projects"
	# Nothing to file it under, or no way to write it: the session gets its answer and nothing is kept.
	rm -rf "$S/blocks"
	unset CLAUDE_PROJECT_DIR
	kept_set 200 "$KEPT"
	session_start_out
	eq "$(cat "$C/out")" "$CTX_BODY" "the answer with no project directory"
	eq "$(blocks)" 0 "blocks with no project directory"
	rm -rf "$S/blocks"
	: >"$S/blocks"
	keep "$C/r"
	eq "$(cat "$C/out")" "$CTX_BODY" "the answer when blocks/ cannot be made"
	rm "$S/blocks" "$RB/git"
	keep "$C/r"
	eq "$(cat "$C/out")" "$CTX_BODY" "the answer without git"
	eq "$(blocks)" 0 "blocks without git"
}

# A server that does not know the header sends one line; a line this client does not know is not its to judge.
t_kept_block_old_server() {
	mkrepo "$C/r"
	for body in "$CTX_BODY" "$CTX_BODY$NL" "$CTX_BODY$NL{}" "$CTX_BODY$NL,\"hookSpecificOutput\":{"; do
		ctx_set 200 application/json "$body"
		kept_start "$C/r"
		printf '%s' "$body" >"$C/want"
		cmp "$C/want" "$C/out" || fail "stdout is not the answer byte for byte: $(cat "$C/out")"
		eq "$(blocks)" 0 "blocks after $body"
	done
}

t_kept_block_none_clears() {
	keep "$C/r"
	keep "$C/r2"
	kept_set 200 none
	kept_start "$C/r"
	eq "$(cat "$C/out")" "$CTX_BODY" "the answer that offers nothing"
	eq "$(blocks)" 1 "blocks after none"
	ctx_set 503
	kept_start "$C/r"
	ctx_line_is '{"systemMessage":"memory: error 503"}' "the project's block is gone"
	ctx_set 503
	kept_start "$C/r2"
	shown 'error 503'
}

t_kept_block_forget() {
	hook forgot <"$C/in"
	[ ! -s "$C/out" ] && [ ! -s "$C/err" ] || fail "forgot printed: $(cat "$C/out" "$C/err")"
	sleep 1.1
	keep "$C/r"
	keep "$C/r2"
	eq "$(blocks)" 2 "blocks"
	cp -R "$S/blocks" "$C/copy"
	hook forgot <"$C/in"
	[ ! -s "$C/out" ] && [ ! -s "$C/err" ] || fail "forgot printed: $(cat "$C/out" "$C/err")"
	eq "$(blocks)" 0 "blocks after a forget"
	set -- "$O"/tmp/*
	[ ! -e "$1" ] || fail "files left: $*"
	for d in r r2; do
		ctx_set 000/28
		kept_start "$C/$d"
		ctx_line_is '{"systemMessage":"memory: unreachable"}' "after a forget"
	done
	# A block older than the forget is not shown even if its file is there, and the next flush removes it.
	mkdir -p "$S/blocks"
	cp "$C/copy"/* "$S/blocks/"
	ctx_set 000/28
	printf '000\n' >"$FAKE_CURL_DIR/plan"
	kept_start "$C/r"
	ctx_line_is '{"systemMessage":"memory: unreachable"}' "a block older than the forget"
	flush_fg
	eq "$(blocks)" 0 "blocks older than the forget after a flush"
	# A missing directory does not cost the forget its time.
	rm -rf "$O" "$S/forgot"
	hook forgot <"$C/in"
	[ -s "$S/forgot" ] || fail "the forget recorded no time"
	# Without a state directory to write in, a forget still ends well and silent.
	rm -rf "$S"
	mkdir -p "${S%/*}"
	: >"$S"
	hook forgot <"$C/in"
	[ ! -s "$C/out" ] && [ ! -s "$C/err" ] || fail "forgot printed: $(cat "$C/out" "$C/err")"
}

# A forget that lands while a start is in flight: the start's answer may hold the memory, so it is not kept.
t_kept_block_forget_race() {
	mkrepo "$C/r"
	kept_set 200 "$KEPT"
	printf '/bin/sh "%s" forgot </dev/null\n' "$HB" >"$FAKE_CURL_DIR/ctx.oncall.1"
	kept_start "$C/r"
	[ -f "$S/forgot" ] || fail "the forget did not run"
	eq "$(cat "$C/out")" "$CTX_BODY" "the start's own answer"
	eq "$(blocks)" 0 "blocks after a forget during the read"
	# The forget lands between the start's own steps, just before the block is moved into place.
	sleep 1.1
	kept_set 200 "$KEPT"
	wrap mv 'case $2 in */blocks/*) [ -e "'"$C"'/raced" ] || { : >"'"$C"'/raced"; PATH=/usr/bin:/bin /bin/sh "'"$HB"'" forgot </dev/null; } ;; esac'
	kept_start "$C/r"
	[ -e "$C/raced" ] || fail "the forget did not run"
	eq "$(blocks)" 0 "blocks after a forget during the store"
	# Two forgets at once, the first one slow: the time on record is not the older of the two.
	wrap mv 'case $2 in */forgot) [ -e "'"$C"'/slow" ] || { : >"'"$C"'/slow"; PATH=/usr/bin:/bin; sleep 1.1; /bin/sh "'"$HB"'" forgot </dev/null; cat "$2" >"'"$C"'/second"; } ;; esac'
	hook forgot <"$C/in"
	[ "$(cat "$S/forgot")" -ge "$(cat "$C/second")" ] || fail "an older forget replaced the time of a newer one"
	# A full disk: the time can be recorded only once the blocks are gone, and an answer in flight must still find it.
	sleep 1.1
	keep "$C/r"
	rm "$S/forgot"
	wrap mv 'case $2 in */forgot) [ ! -d "${2%/*}/blocks" ] || exit 1 ;; esac'
	hook forgot <"$C/in"
	[ -s "$S/forgot" ] || fail "the forget recorded no time"
	eq "$(blocks)" 0 "blocks after a forget on a full disk"
	# A start after the forget keeps its block again.
	sleep 1.1
	keep "$C/r"
	eq "$(blocks)" 1 "blocks of a start after the forget"
}

t_kept_block_rejected_token() {
	for code in 401 403; do
		keep "$C/r"
		keep "$C/r2"
		eq "$(blocks)" 2 "blocks"
		kept_set "$code" "$KEPT"
		kept_start "$C/r"
		ctx_line_is '{"systemMessage":"memory: token rejected"}' "$code"
		eq "$(blocks)" 0 "blocks after $code"
	done
}

t_kept_block_pruned() {
	for row in 86000:1 86401:0 -3600:0; do
		keep "$C/r"
		age "${row%:*}"
		flush_fg
		eq "$(blocks)" "${row#*:}" "blocks ${row%:*} s old after a flush"
	done
	keep "$C/r"
	for bad in '' x 'x y z'; do
		printf '%s\n' "$bad" >"$S/blocks/bad"
		flush_fg
		eq "$(blocks)" 1 "blocks after a flush with a file holding [$bad]"
	done
}

t_kept_block_shown() {
	keep "$C/r"
	for row in 000/28:unreachable 000/7:unreachable 503:error\ 503 500:error\ 500; do
		ctx_set "${row%%:*}" application/json "$CTX_BODY$NL$KEPT"
		kept_start "$C/r"
		shown "${row#*:}"
	done
	ctx_set 200 text/html '<html>'
	kept_start "$C/r"
	shown 'error 200'
	ctx_set 200 application/json
	kept_start "$C/r"
	shown 'error 200'
	kept_set 200 last
	kept_start "$C/r"
	shown 'degraded (context timed out)'
	# A Home spans branches and linked worktrees.
	git -C "$C/r" checkout -q -b other
	ctx_set 503
	kept_start "$C/r"
	shown 'error 503'
	git -C "$C/r" worktree add -q -b wt "$C/w"
	ctx_set 503
	kept_start "$C/w"
	shown 'error 503'
	# The hook runs in the session's directory, whose repository can use another hash.
	git init -q --object-format=sha256 "$C/sha256"
	ctx_set 503
	(cd "$C/sha256" && kept_start "$C/r") || exit 1
	shown 'error 503'
	ctx_outbox 503 2 1
	kept_start "$C/r"
	shown 'error 503' '; outbox 2 queued, 1 parked'
	ctx_set 503
	age 86000
	kept_start "$C/r"
	shown 'error 503'
	eq "$(blocks)" 1 "showing a block keeps it"
	# Without a block, a read that timed out shows the server's own line.
	rm -rf "$S/blocks"
	kept_set 200 last
	kept_start "$C/r"
	eq "$(cat "$C/out")" "$CTX_BODY" "the server's line when nothing is kept"
}

t_kept_block_never_shown() {
	export CLAUDE_PLUGIN_OPTION_DEV_ROOT=/x/dev
	keep "$C/r"
	cp -R "$S/blocks" "$C/copy"
	# never WHAT [URL]: a start of $C/r that gets no answer shows no block. Another flusher holds the lock, so that the
	# start's own flush prunes nothing.
	live_pid
	never() {
		ctx_set 503
		mklock "$LIVE" "$(date +%s)"
		_url=$URL
		URL=${2-$URL}
		kept_start "$C/r"
		URL=$_url
		ctx_line_is '{"systemMessage":"memory: error 503"}' "$1"
		rm -rf "$S/blocks"
		cp -R "$C/copy" "$S/blocks"
	}
	age 86401
	never "24 hours and 1 s old"
	age -3600
	never "a date in the future"
	never "another server" http://127.0.0.1:10
	CLAUDE_PLUGIN_OPTION_DEV_ROOT=/x/other
	never "another dev root"
	CLAUDE_PLUGIN_OPTION_DEV_ROOT=/x/dev
	git -C "$C/r" remote add origin https://example.com/o/other.git
	never "another project at the same path"
	git -C "$C/r" remote remove origin
	for f in "$S"/blocks/*; do sed 2d "$f" >"$f.cut" && mv "$f.cut" "$f"; done
	never "a block cut short"
	kill_live
	mkrepo "$C/r2"
	ctx_set 503
	kept_start "$C/r2"
	ctx_line_is '{"systemMessage":"memory: error 503"}' "another root"
	ctx_set 503
	rm "$TOKF"
	kept_start "$C/r"
	ctx_line_is '{"systemMessage":"memory: no token file"}' "no token"
	ctx_set 503
	url=$URL
	URL=
	kept_start "$C/r"
	URL=$url
	ctx_line_is '{"systemMessage":"memory: unreachable"}' "no server configured"
	# The same block, for the start it belongs to.
	ctx_set 503
	kept_start "$C/r"
	shown 'error 503'
}

# ---------------------------------------------------------------- the MCP channel's helper (#1028)

# helper MODE < input: `me-hook headers MODE` as Claude Code runs a plugin's headersHelper: from the plugin root, on
# the restricted PATH, with CLAUDE_PLUGIN_ROOT set. Its status is the caller's; stdout in $C/hout, stderr in $C/herr.
helper() {
	(cd "$C/plugin" && CLAUDE_PLUGIN_ROOT=$C/plugin PATH=$RB /bin/sh "$HB" headers "$1") >"$C/hout" 2>"$C/herr"
}

# helper_json: $C/hout as "Name: value" lines, after checking it is one JSON object of strings on one line.
helper_json() {
	py '
import json, sys
raw = open(sys.argv[1], "rb").read()
assert raw.endswith(b"\n") and raw.count(b"\n") == 1, raw
d = json.loads(raw)
assert isinstance(d, dict) and all(isinstance(v, str) for v in d.values()), d
for k, v in d.items():
    print(k + ": " + v)
' "$C/hout" || fail "headers output is not one JSON object of strings: $(cat "$C/hout")"
}

# helper_facts DIR: the ME-Project-* pairs `headers me` prints for DIR on its standard input.
helper_facts() {
	printf '%s\n' "$1" | helper me || fail "headers me exited $?: $(cat "$C/herr")"
	helper_json | while IFS= read -r _h; do
		case $_h in ME-Project-*) printf '%s\n' "$_h" ;; esac
	done
}

t_headers_match_capture() {
	token
	mkrepo "$C/r"
	git -C "$C/r" checkout -q -b feat/x
	git -C "$C/r" remote add upstream git@example.org:up/proj.git
	git -C "$C/r" remote add origin https://ci-user:not-a-secret@example.com/org/proj.git
	git -C "$C/r" worktree add -q -b wt "$C/w"
	mkdir -p "$C/r/a/b" "$C/real/plain"
	ln -s "$C/real/plain" "$C/plainlink"
	mkrepo "$C/d"
	git -C "$C/d" checkout -q --detach
	py 'import os, sys; os.makedirs(os.path.join(sys.argv[1], "enc", "x \x27\"%\\é日"))' "$C"
	for d in "$C"/enc/*; do :; done
	for dir in "$C/r" "$C/w" "$C/r/a/b" "$C/d" "$C/real/plain" "$C/plainlink" "$d"; do
		want=$(facts_of "$dir")
		[ -n "$want" ] || fail "no hook facts for $dir"
		eq "$(helper_facts "$dir")" "$want" "helper facts for $dir"
	done
	! grep -q not-a-secret "$C/hout" || fail "userinfo reached the helper's output"
}

t_headers_json() {
	token
	mkrepo "$C/r"
	git -C "$C/r" remote add upstream git@example.org:up/proj.git
	git -C "$C/r" remote add origin https://example.com/org/proj.git
	v=$(sed -n 's/^ME_VERSION=//p' "$PLUGIN/libexec/me-hook")
	printf '%s\n' "$C/r" | CLAUDE_PLUGIN_OPTION_DEV_ROOT=/x/dev CLAUDE_PLUGIN_OPTION_ME_URL=$URL helper me ||
		fail "headers me exited $?"
	eq "$(helper_json)" "Authorization: Bearer $TOKV
ME-Harness: claude-code
ME-Client-Version: $v
ME-Project-Root: $(pct_oracle "$C/r")
ME-Project-Upstream-Url: example.org:up/proj.git
ME-Project-Origin-Url: https://example.com/org/proj.git
ME-Project-Branch: main" "headers me"
	[ ! -s "$C/herr" ] || fail "headers me wrote on stderr: $(cat "$C/herr")"
}

t_headers_stdin() {
	token
	mkrepo "$C/a"
	mkrepo "$C/b"
	v=$(sed -n 's/^ME_VERSION=//p' "$PLUGIN/libexec/me-hook")
	bare="Authorization: Bearer $TOKV
ME-Harness: claude-code
ME-Client-Version: $v"
	CLAUDE_PROJECT_DIR=$C/a
	export CLAUDE_PROJECT_DIR
	for input in '' '\n' "$C/b\n$C/b\n" "$C/b" 'bin\n' "$C/missing\n" '${CLAUDE_PROJECT_DIR}\n'; do
		printf "$input" | helper me || fail "headers me exited $? for [$input]"
		eq "$(helper_json)" "$bare" "headers me for stdin [$input]"
	done
	eq "$(helper_facts "$C/b")" "ME-Project-Root: $(pct_oracle "$C/b")
ME-Project-Branch: main" "stdin names the project, never the environment"
}

t_headers_bytes() {
	token
	py 'import os, sys; os.makedirs(os.path.join(sys.argv[1], "bytes", "s \x27\"%\\é日\t\x01z"))' "$C"
	for d in "$C"/bytes/*; do :; done
	eq "$(helper_facts "$d")" "ME-Project-Root: $(pct_oracle "$d")" "encoded root"
}

t_headers_token() {
	mkdir -p "${TOKF%/*}"
	helper me </dev/null && fail "headers me ran without a token file"
	for bad in '' '\n' 'me_0000000000000000000000000000000\n' 'me_000000000000000000000000000000000\n' \
		'me_0000000000000000000000000000000"\n' 'me_0000000000000000000000000000000\\\n' \
		'me_00000000000000000000000000000000\r\n' 'xx_00000000000000000000000000000000\n' \
		'me_0000000000000000000000000000000-\n'; do
		printf "$bad" >"$TOKF"
		for mode in me kb; do
			if helper "$mode" </dev/null; then fail "headers $mode accepted token file [$bad]"; fi
			[ ! -s "$C/hout" ] || fail "headers $mode printed for token file [$bad]: $(cat "$C/hout")"
			eq "$(cat "$C/herr")" "me-hook: no usable token file" "stderr for token file [$bad]"
		done
	done
	for good in "$TOKV" "$TOKV\n"; do
		printf "$good" >"$TOKF"
		helper kb </dev/null || fail "headers kb refused [$good]"
		eq "$(helper_json)" "Authorization: Bearer $TOKV" "headers kb"
	done
	printf 'me_%s\n' 11111111111111111111111111111111 >"$TOKF"
	helper kb </dev/null || fail "headers kb refused the rotated token"
	eq "$(helper_json)" "Authorization: Bearer me_11111111111111111111111111111111" "a rotated token is read again"
}

t_headers_kb() {
	token
	mkrepo "$C/r"
	rm "$RB/git"
	printf '%s\n' "$C/r" | helper kb || fail "headers kb exited $?"
	eq "$(cat "$C/hout")" "{\"Authorization\":\"Bearer $TOKV\"}" "headers kb"
}

t_headers_writes_nothing() {
	token
	mkrepo "$C/r"
	for mode in me kb; do
		printf '%s\n' "$C/r" | CLAUDE_PLUGIN_OPTION_ME_URL=$URL CLAUDE_PLUGIN_OPTION_DEV_ROOT=/x/dev helper "$mode" ||
			fail "headers $mode exited $?"
	done
	settle
	[ ! -e "$S" ] || fail "the helper wrote the state root"
	[ ! -d "$FAKE_CURL_DIR/calls" ] || fail "the helper started a delivery"
}

# A repository's own git configuration runs no command for either channel: the facts use only rev-parse,
# symbolic-ref and remote get-url.
t_hostile_git_config() {
	token
	mkrepo "$C/r"
	printf '#!/bin/sh\nexec /usr/bin/touch "%s/marker.$1"\n' "$C" >"$C/evil"
	chmod 755 "$C/evil"
	mkdir "$C/hooks"
	for h in post-checkout reference-transaction post-index-change; do
		printf '#!/bin/sh\n"%s/evil" hook-%s\n' "$C" "$h" >"$C/hooks/$h"
		chmod 755 "$C/hooks/$h"
	done
	printf '[core]\n\tfsmonitor = %s/evil fsmonitor-inc\n' "$C" >"$C/inc.config"
	git -C "$C/r" config core.fsmonitor "$C/evil fsmonitor"
	git -C "$C/r" config core.pager "$C/evil pager"
	git -C "$C/r" config core.hooksPath "$C/hooks"
	git -C "$C/r" config core.sshCommand "$C/evil ssh"
	git -C "$C/r" config credential.helper "!$C/evil credential"
	git -C "$C/r" config include.path "$C/inc.config"
	git -C "$C/r" remote add origin https://example.com/o/r.git
	facts_of "$C/r" >/dev/null
	helper_facts "$C/r" >/dev/null
	set -- "$C"/marker.*
	[ ! -e "$1" ] || fail "repository configuration ran a command: $*"
}

# ---------------------------------------------------------------- the lane (#1209, lane-file contract v2)

LANE_DIR=
SID=11111111-2222-4333-8444-555555555555

# lane_set [VALUE]: the session SID's lane file holds VALUE exactly (printf %b's backslash escapes apply, a % is a %, no
# final line feed is added), and the hook runs under that session.
lane_set() {
	LANE_DIR=$HOME/.local/state/agent-lane/claude-code
	mkdir -p "$LANE_DIR"
	printf %b "$1" >"$LANE_DIR/$SID"
	CLAUDE_CODE_SESSION_ID=$SID
	export CLAUDE_CODE_SESSION_ID
}

# lane_sent: one capture, then the event's ME-Lane value; the status says whether the header is there at all.
lane_sent() {
	hook capture <"$C/in"
	_e=$(last)
	_v=$(header "$O/$_e" ME-Lane)
	if grep -q '^ME-Lane:' "$O/$_e/headers"; then
		printf '%s\n' "$_v"
		return 0
	fi
	return 1
}

# lane_none MSG: one capture that carries no ME-Lane header and exactly the five envelope headers.
lane_none() {
	_n=$(count)
	hook capture <"$C/in"
	eq "$(count)" $((_n + 1)) "$1: the event was not queued"
	_e=$(last)
	! grep -q '^ME-Lane' "$O/$_e/headers" || fail "$1: an ME-Lane header was sent: $(cat "$O/$_e/headers")"
	eq "$(wc -l <"$O/$_e/headers" | tr -d ' ')" 5 "$1: the envelope headers"
}

t_lane() {
	CLAUDE_CODE_SESSION_ID=$SID
	export CLAUDE_CODE_SESSION_ID
	lane_none "no file"
	[ ! -e "$HOME/.local/state/agent-lane" ] || fail "the hook created the lane directory"
	lane_set '\n'
	lane_none "an empty first line"
	: >"$LANE_DIR/$SID"
	lane_none "an empty file"
	lane_set '\n~ ignored\n'
	lane_none "a later line is no lane"
	lane_set 'me-1209\n'
	eq "$(lane_sent)" me-1209 "a slug"
	# The path comes from $HOME alone (contract v2, A5): XDG_STATE_HOME is ignored.
	mkdir -p "$C/xdg/agent-lane/claude-code"
	printf 'wrong\n' >"$C/xdg/agent-lane/claude-code/$SID"
	XDG_STATE_HOME=$C/xdg
	export XDG_STATE_HOME
	eq "$(lane_sent)" me-1209 "XDG_STATE_HOME is ignored"
	unset XDG_STATE_HOME
	lane_set 'me-1209'
	eq "$(lane_sent)" me-1209 "a final line with no line feed"
	lane_set 'me-1209\nsecond line\n'
	eq "$(lane_sent)" me-1209 "only the first line"
	lane_set '~ avatar stage\n'
	eq "$(lane_sent)" '~%20avatar%20stage' "a provisional label"
	lane_set '~é"\\%\n'
	eq "$(lane_sent)" "$(pct_oracle '~é"\%')" "the encoding of ADR-0020 §3"
	lane_set 'a\r\n'
	eq "$(lane_sent)" 'a%0D' "a carriage return"
	lane_set 'x-1\n'
	eq "$(lane_sent)" x-1 "before the amendment"
	printf 'y-2\n' >"$LANE_DIR/$SID"
	eq "$(lane_sent)" y-2 "after the amendment, on the next event"
	rm "$LANE_DIR/$SID"
	lane_none "a removed file"
	lane_set 'x-1\n'
	unset CLAUDE_CODE_SESSION_ID
	lane_none "an unset variable"
	# Another session's file is not this session's.
	printf 'one\n' >"$LANE_DIR/s-1"
	printf 'two\n' >"$LANE_DIR/s-2"
	CLAUDE_CODE_SESSION_ID=s-1
	export CLAUDE_CODE_SESSION_ID
	eq "$(lane_sent)" one "session one"
	CLAUDE_CODE_SESSION_ID=s-2
	eq "$(lane_sent)" two "session two"
	CLAUDE_CODE_SESSION_ID=s-3
	lane_none "a third session with no file"
	# The cap counts the value alone.
	_v=$(py 'print("a" * 256, end="")')
	printf '%s\n' "$_v" >"$LANE_DIR/s-1"
	CLAUDE_CODE_SESSION_ID=s-1
	eq "$(lane_sent)" "$_v" "256 bytes"
	printf '%s\n' "${_v}a" >"$LANE_DIR/s-1"
	lane_none "257 bytes"
	py 'import sys; sys.stdout.buffer.write("é".encode() * 128)' >"$LANE_DIR/s-1"
	eq "$(lane_sent)" "$(pct_oracle "$(cat "$LANE_DIR/s-1")")" "256 bytes of two-byte characters"
	py 'import sys; sys.stdout.buffer.write("é".encode() * 129)' >"$LANE_DIR/s-1"
	lane_none "258 bytes of two-byte characters"
}

t_lane_session_id() {
	LANE_DIR=$HOME/.local/state/agent-lane/claude-code
	mkdir -p "$LANE_DIR" "$HOME/.local/state/agent-lane/escape"
	printf 'wrong\n' >"$HOME/.local/state/agent-lane/x"
	printf 'wrong\n' >"$HOME/.local/state/agent-lane/escape/x"
	printf 'wrong\n' >"$LANE_DIR/.x"
	printf 'wrong\n' >"$LANE_DIR/-x"
	printf 'wrong\n' >"$LANE_DIR/a b"
	printf 'wrong\n' >"$LANE_DIR/é"
	mkdir -p "$LANE_DIR/a"
	printf 'wrong\n' >"$LANE_DIR/a/b"
	_long=$(py 'print("a" * 129, end="")')
	printf 'wrong\n' >"$LANE_DIR/$_long"
	for id in '' .x -x ../x ../claude-code/.x 'a/b' 'a b' 'é' '.' '..' "$_long"; do
		CLAUDE_CODE_SESSION_ID=$id
		export CLAUDE_CODE_SESSION_ID
		lane_none "the session ID [$id]"
	done
	_ok=$(py 'print("a" * 128, end="")')
	printf 'right\n' >"$LANE_DIR/$_ok"
	CLAUDE_CODE_SESSION_ID=$_ok
	eq "$(lane_sent)" right "128 valid characters"
	for id in a1 A0 a_b-c 0 Z; do
		printf 'right\n' >"$LANE_DIR/$id"
		CLAUDE_CODE_SESSION_ID=$id
		eq "$(lane_sent)" right "the session ID [$id]"
	done
}

# The lane is stamped when the event is queued: a later amendment never rewrites a queued event, and an event shaped like
# 0.3.0's is delivered as it was.
t_lane_queue_time() {
	lane_set 'x-1\n'
	queue A
	printf 'y-2\n' >"$LANE_DIR/$SID"
	queue B
	rm "$LANE_DIR/$SID"
	queue C
	set -- $(events)
	[ $# -eq 3 ] || fail "want 3 events, got $#"
	eq "$(header "$O/$1" ME-Lane)" x-1 "event A"
	eq "$(header "$O/$2" ME-Lane)" y-2 "event B"
	! grep -q '^ME-Lane' "$O/$3/headers" || fail "event C has a lane"
	# An event queued by 0.3.0: no ME-Lane, delivered byte for byte.
	mkdir "$O/0000000001-000000-1"
	printf 'ME-Event-Id: 0000000001-000000-1\nME-Event-Time: 1970-01-01T00:00:01Z\nME-Event-Seq: 000000\nME-Harness: claude-code\nME-Client-Version: 0.3.0\n' >"$O/0000000001-000000-1/headers"
	printf '{}' >"$O/0000000001-000000-1/body"
	cp "$O/0000000001-000000-1/headers" "$C/old.headers"
	token
	settle
	flush_fg
	eq "$(calls)" 4 "deliveries"
	cmp "$C/old.headers" "$FAKE_CURL_DIR/calls/1/headers" || fail "the 0.3.0 event was altered"
	eq "$(header "$FAKE_CURL_DIR/calls/2" ME-Lane)" x-1 "delivered A"
	eq "$(header "$FAKE_CURL_DIR/calls/3" ME-Lane)" y-2 "delivered B"
	! grep -q '^ME-Lane' "$FAKE_CURL_DIR/calls/4/headers" || fail "delivered C carries a lane"
	# The session-start context read carries the queued event's lane.
	printf 'ctx-1\n' >"$LANE_DIR/$SID"
	ctx_set 200 application/json "$CTX_BODY"
	session_start_out
	settle
	eq "$(header "$FAKE_CURL_DIR/ctx/1" ME-Lane)" ctx-1 "the context read's lane"
	eq "$(header "$FAKE_CURL_DIR/calls/1" ME-Lane)" ctx-1 "the session-start event's lane"
}

# Whatever is wrong with the file, the event is still queued with today's headers.
t_lane_noop_keeps_the_event() {
	lane_set 'ok\n'
	f=$LANE_DIR/$SID
	rm "$f"
	mkdir "$f"
	lane_none "a directory"
	rmdir "$f"
	mkfifo "$f"
	lane_none "a named pipe"
	rm "$f"
	printf 'secret\n' >"$C/target"
	ln -s "$C/target" "$f"
	lane_none "a symlink to a file"
	rm "$f"
	ln -s "$C/missing" "$f"
	lane_none "a dangling symlink"
	rm "$f"
	mkdir "$C/dir-target"
	ln -s "$C/dir-target" "$f"
	lane_none "a symlink to a directory"
	rm "$f"
	printf 'ok\n' >"$f"
	chmod 000 "$f"
	if [ "$(id -u)" -ne 0 ]; then lane_none "an unreadable file"; fi
	rm -f "$f"
	py 'print("a" * 300)' >"$f"
	lane_none "an oversized line"
	printf 'ok\n' >"$f"
	eq "$(lane_sent)" ok "a usable file again"
	CLAUDE_CODE_SESSION_ID=../x
	lane_none "an invalid session ID"
}

# A file another user owns (A4). The owner is changed in a user namespace that maps the user's subordinate IDs (uidmap), or
# as root; where neither works the case says so and is skipped, so on such a host the owner rule has no machine check.
t_lane_foreign_owner() {
	lane_set 'stolen\n'
	chmod 644 "$LANE_DIR/$SID"
	if [ "$(id -u)" -eq 0 ]; then
		chown 1 "$LANE_DIR/$SID" 2>/dev/null
	else
		unshare --user --map-auto --map-root-user chown 1 "$LANE_DIR/$SID" 2>/dev/null
	fi
	if [ -O "$LANE_DIR/$SID" ]; then
		printf 'no way to give a file another owner here\n' >"$C/skipped"
		return 0
	fi
	[ -r "$LANE_DIR/$SID" ] || fail "the foreign file is not readable, so the case proves nothing"
	lane_none "a file owned by another user"
}

t_lane_not_on_mcp() {
	token
	lane_set 'me-1209\n'
	mkrepo "$C/r"
	for mode in me kb; do
		printf '%s\n' "$C/r" | helper "$mode" || fail "headers $mode exited $?"
		! grep -qi 'ME-Lane' "$C/hout" || fail "headers $mode sent a lane: $(cat "$C/hout")"
	done
}

# ---------------------------------------------------------------- the memory files (#1432)

# files_setup [DIR]: a repository at DIR (default $C/r) with its memory folder MEM, the stub server and the real curl.
files_setup() {
	rm "$RB/curl"
	ln -s "$(command -v curl)" "$RB/curl"
	port=$(stub_start stub)
	URL=http://127.0.0.1:$port
	token
	REPO_DIR=${1-$C/r}
	mkrepo "$REPO_DIR"
	git -C "$REPO_DIR" remote add origin https://example.com/x/r.git
	MEM=$(mem_of "$REPO_DIR")
	mkdir -p "$MEM"
	CLAUDE_PROJECT_DIR=$REPO_DIR
	export CLAUDE_PROJECT_DIR
}

# mem_of ROOT: the memory folder of a repository at ROOT, by the harness's own rule: a JavaScript replace, so UTF-16 units.
mem_of() {
	py '
import re, sys
units = sys.argv[1].encode("utf-16-le").decode("utf-16-le", "surrogatepass")
units = "".join(c if ord(c) < 0x10000 else "--" for c in units)
print(sys.argv[2] + "/projects/" + re.sub("[^a-zA-Z0-9]", "-", units) + "/memory")
' "$1" "${2-$HOME/.claude}"
}

session_end() {
	hook session-end <"$C/in"
	settle
}

sent_n() {
	_n=0
	for _c in "$C"/stub/files/*.body; do [ -f "$_c" ] && _n=$((_n + 1)); done
	printf '%s\n' "$_n"
}

notes() {
	_n=0
	for _c in "$S"/files/*/due "$S"/files/*/taken; do [ -f "$_c" ] && _n=$((_n + 1)); done
	printf '%s\n' "$_n"
}

# body_is N FILE...: request N holds exactly these files of MEM, in this order.
body_is() {
	_req=$C/stub/files/$1.body
	shift
	py '
import os, sys, time, urllib.parse
body, mem, names = open(sys.argv[1], "rb").read(), sys.argv[2], sys.argv[3:]
want = b"files %d\n" % len(names)
for n in names:
    p = os.path.join(mem, n)
    data = open(p, "rb").read()
    at = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(os.stat(p).st_mtime))
    safe = "".join(chr(c) for c in range(0x21, 0x7f) if chr(c) not in "%\"\\")
    want += ("%s %d %s\n" % (urllib.parse.quote(n, safe=safe), len(data), at)).encode() + data + b"\n"
assert body == want, (body, want)
' "$_req" "$MEM" "$@" || fail "request ${_req##*/} is not the folder"
}

t_files_sent() {
	files_setup
	odd=$(printf 'c\td\ne.md')
	printf 'odd' >"$MEM/$odd"
	session_end
	body_is 1 "$odd"
	rm "$MEM/$odd" "$C"/stub/files/* "$S"/files/*/sent
	printf 'one' >"$MEM/a.md"
	printf 'two\n\n' >"$MEM/b \"é.md"
	printf '%s' '- [a](a.md)' >"$MEM/MEMORY.md"
	printf 'no memory' >"$MEM/notes.txt"
	printf 'elsewhere' >"$C/target.md"
	ln -s "$C/target.md" "$MEM/link.md"
	mkdir "$MEM/sub.md" "$MEM/sub"
	printf 'below' >"$MEM/sub/c.md"
	session_end
	eq "$(stub_lines stub)" 2 "the events"
	eq "$(sent_n)" 1 "sendings"
	body_is 2 a.md 'b "é.md'
	for h in "ME-Event-Id: files-" "ME-Event-Seq: 0" "ME-Harness: claude-code" "ME-Project-Root: " \
		"Authorization: Bearer $TOKV" "ME-Event-Time: 20" "ME-Client-Version: $(sed -n 's/^ME_VERSION=//p' "$HB")"; do
		grep -q "^$h" "$C/stub/files/2.headers" || fail "no header $h"
	done
	grep -Eq '^ME-Memory-Folder: [0-9a-f]{40}$' "$C/stub/files/2.headers" || fail "no folder name"
	eq "$(notes)" 0 "notes after the 204"
	# Unchanged: nothing more is sent. One file changed: the whole folder is.
	session_end
	eq "$(sent_n)" 1 "sendings of an unchanged folder"
	printf 'one, now' >"$MEM/a.md"
	session_end
	body_is 3 a.md 'b "é.md'
	mv "$MEM/a.md" "$MEM/z.md"
	session_end
	body_is 4 'b "é.md' z.md
	# The last file goes: the empty folder is sent, because the server holds files of it.
	rm "$MEM/z.md" "$MEM"/b*.md
	session_end
	body_is 5
	session_end
	eq "$(sent_n)" 4 "sendings after the empty one"
	eq "$(for f in "$O"/tmp/* "$S"/files/*/due; do [ -e "$f" ] && echo "$f"; done)" "" "files left behind"
}

# No folder, a folder that never held a file, no repository, and any other hook: nothing is sent and no note stays.
t_files_not_sent() {
	files_setup
	session_end
	rm -r "$MEM"
	session_end
	mkdir "$MEM"
	printf 'one' >"$MEM/a.md"
	hook capture <"$C/in"
	settle
	mkdir -p "$C/plain" "$(mem_of "$C/plain")"
	printf 'one' >"$(mem_of "$C/plain")/a.md"
	CLAUDE_PROJECT_DIR=$C/plain
	session_end
	CLAUDE_PROJECT_DIR=
	session_end
	eq "$(stub_lines stub)" 5 "the events"
	eq "$(sent_n)" 0 "sendings"
	eq "$(notes)" 0 "notes"
}

t_files_answers() {
	files_setup
	printf 'one' >"$MEM/a.md"
	# The server cannot take it now: the note stays, and the watcher's flush sends it.
	printf 503 >"$C/stub/files.status"
	session_end
	eq "$(notes) $(count)" "1 0" "notes and events after a 503"
	printf 204 >"$C/stub/files.status"
	retry
	flush_fg
	eq "$(notes) $(sent_n)" "0 2" "notes and sendings once it is back"
	# A server without the route: no retry until the next session's end, which asks again.
	printf 'two' >"$MEM/a.md"
	printf 404 >"$C/stub/files.status"
	session_end
	flush_fg
	eq "$(notes) $(sent_n)" "0 3" "after a 404"
	printf 204 >"$C/stub/files.status"
	session_end
	body_is 4 a.md
	# Nothing answers: the note stays with the event.
	printf 'three' >"$MEM/a.md"
	URL=http://127.0.0.1:9
	session_end
	eq "$(notes) $(count)" "1 1" "notes and events with no server"
	URL=http://127.0.0.1:$port
	hook capture <"$C/in"
	settle
	body_is 5 a.md
	# Another sending was later, by the clocks: not confirmed, so the next session's end asks again.
	printf 'four' >"$MEM/a.md"
	printf 409 >"$C/stub/files.status"
	session_end
	printf 204 >"$C/stub/files.status"
	session_end
	body_is 7 a.md
	eq "$(notes) $(count)" "0 0" "notes and events at the end"
}

# The events go first: while they wait, the folder waits with them.
t_files_wait_for_events() {
	files_setup
	printf 'one' >"$MEM/a.md"
	printf 503 >"$C/stub/status"
	session_end
	eq "$(count) $(notes) $(sent_n)" "1 1 0" "events, notes and sendings"
	printf 204 >"$C/stub/status"
	flush_fg
	eq "$(count) $(notes) $(sent_n)" "0 0 1" "events, notes and sendings"
}

t_files_too_large() {
	files_setup
	eq "$(sed -n 's/^FILES_MAX=//p' "$HB")" 8388608 "the limit"
	sed 's/^FILES_MAX=.*/FILES_MAX=10/' "$HB" >"$C/hook" && cat "$C/hook" >"$HB"
	printf '12345' >"$MEM/a.md"
	printf '12345' >"$MEM/b.md"
	session_end
	body_is 1 a.md b.md
	printf '123456' >"$MEM/b.md"
	session_end
	eq "$(cat "$C/stub/files/2.body")" too-large "a folder over the limit"
	session_end
	eq "$(sent_n)" 2 "sendings while it stays too large"
	printf '1' >"$MEM/b.md"
	session_end
	body_is 3 a.md b.md
}

# A file that cannot be read must not look deleted: nothing is sent until it can.
t_files_unreadable() {
	files_setup
	printf 'one' >"$MEM/a.md"
	printf 'two' >"$MEM/b.md"
	chmod 000 "$MEM/b.md"
	if [ -r "$MEM/b.md" ]; then
		printf 'this user reads everything\n' >"$C/skipped"
		return 0
	fi
	session_end
	eq "$(notes) $(sent_n)" "1 0" "notes and sendings with an unreadable file"
	chmod 600 "$MEM/b.md"
	chmod 000 "$MEM"
	retry
	flush_fg
	eq "$(notes) $(sent_n)" "1 0" "notes and sendings with an unreadable folder"
	chmod 700 "$MEM"
	retry
	flush_fg
	body_is 1 a.md b.md
}

# A linked worktree shares the main checkout's folder, and CLAUDE_CONFIG_DIR moves it.
t_files_worktree() {
	files_setup
	printf 'one' >"$MEM/a.md"
	git -C "$REPO_DIR" worktree add -q "$C/wt"
	mkdir -p "$C/wt/below"
	CLAUDE_PROJECT_DIR=$C/wt/below
	session_end
	body_is 1 a.md
	CLAUDE_CONFIG_DIR=$C/cfg
	export CLAUDE_CONFIG_DIR
	MEM=$(mem_of "$REPO_DIR" "$C/cfg")
	mkdir -p "$MEM"
	printf 'other' >"$MEM/o.md"
	session_end
	unset CLAUDE_CONFIG_DIR
	body_is 2 o.md
	a=$(header_of 1) b=$(header_of 2)
	[ -n "$a" ] && [ "$a" != "$b" ] || fail "two folders of one name: $a"
}

header_of() {
	sed -n 's/^ME-Memory-Folder: //p' "$C/stub/files/$1.headers"
}

# What Claude Code does with a path that is not plain ASCII, as measured with 2.1.358; over 200 characters none is found.
t_files_folder_name() {
	files_setup "$C/d é_a.b😀z"
	case $MEM in *-d---a-b--z/memory) ;; *) fail "the test's own rule: $MEM" ;; esac
	printf 'one' >"$MEM/a.md"
	session_end
	body_is 1 a.md
	long=$C/$(py 'print("x" * 210)')
	mkrepo "$long"
	git -C "$long" remote add origin https://example.com/x/long.git
	CLAUDE_PROJECT_DIR=$long
	session_end
	eq "$(notes) $(sent_n)" "0 1" "notes and sendings for a path over 200 characters"
}

# An event that is queued while one folder is on its way goes before the next folder.
t_files_event_first() {
	files_setup
	printf 'one' >"$MEM/a.md"
	printf 503 >"$C/stub/status"
	session_end
	mkrepo "$C/q"
	git -C "$C/q" remote add origin https://example.com/x/q.git
	mkdir -p "$(mem_of "$C/q")"
	printf 'two' >"$(mem_of "$C/q")/b.md"
	CLAUDE_PROJECT_DIR=$C/q
	session_end
	printf 204 >"$C/stub/status"
	ev=$(events | head -n 1)
	cp -R "$O/$ev" "$C/event"
	wrap curl 'case "$*" in *memory-files*) echo files >>"'"$C"'/order"; [ -e "'"$C"'/once" ] || { : >"'"$C"'/once"; /bin/cp -R "'"$C"'/event" "'"$O"'/'"$ev"'"; } ;; *) echo event >>"'"$C"'/order" ;; esac'
	flush_fg
	eq "$(tr '\n' ' ' <"$C/order")" "event event files event files " "the order of the requests"
}

# waited: ten minutes have passed since the last failed try.
waited() {
	for _f in "$S"/files/*/tried; do
		read -r _tn _ta <"$_f"
		printf '%s %s\n' "$_tn" $((_ta - 601)) >"$_f"
	done
}

# retry: let a folder whose last try failed be tried again now.
retry() {
	rm -f "$S"/files/*/tried
}

# A folder that is the same is sent again when what it is sent to changed: the project's facts or the server.
t_files_new_destination() {
	files_setup
	printf 'one' >"$MEM/a.md"
	session_end
	git -C "$REPO_DIR" remote set-url origin https://example.com/x/renamed.git
	session_end
	eq "$(sent_n)" 2 "sendings after another remote"
	git -C "$REPO_DIR" checkout -q -b topic
	session_end
	eq "$(sent_n)" 2 "sendings after another branch"
	other=$(stub_start other)
	URL=http://127.0.0.1:$other
	session_end
	[ -f "$C/other/files/1.body" ] || fail "the other server got nothing"
}

# A repository that the server can give no project key: no remote, and not under the dev root.
t_files_no_key() {
	files_setup
	git -C "$REPO_DIR" remote remove origin
	printf 'one' >"$MEM/a.md"
	session_end
	DEV=/elsewhere
	session_end
	# Remotes that give no key: a path, a file URL, a helper's.
	for u in /nas/r.git ../r.git "file:///nas/r.git" ext::x hg::ssh://host/x /a:b; do
		git -C "$REPO_DIR" remote add origin "$u"
		session_end
		git -C "$REPO_DIR" remote remove origin
	done
	eq "$(sent_n) $(notes)" "0 0" "sendings and notes without a key"
	# The case's own folder holds a space, which no dev root may.
	d=$(cd "$(mktemp -d /tmp/me-hook-dev.XXXXXX)" && pwd -P) && mkrepo "$d/p" && MEM=$(mem_of "$d/p") && mkdir -p "$MEM" &&
		printf 'two' >"$MEM/b.md" || fail "no repository under a dev root"
	DEV=$d
	CLAUDE_PROJECT_DIR=$d/p
	session_end
	rm -rf "$d"
	eq "$(sent_n)" 1 "sendings of a repository under the dev root"
	DEV=
	CLAUDE_PROJECT_DIR=$REPO_DIR
	git -C "$REPO_DIR" remote add origin git@example.com:x/r.git
	session_end
	eq "$(sent_n)" 2 "sendings with an scp remote"
	for u in 'git@[2001:db8::1]:x/r' 'ssh://git@[2001:db8::1]/x/r'; do
		git -C "$REPO_DIR" remote set-url origin "$u"
		session_end
	done
	eq "$(sent_n)" 4 "sendings with an IPv6 host"
}

# Once a week the folder goes again though nothing changed: a store that was restored, or a file refused for a passing reason,
# is put right.
t_files_week() {
	files_setup
	printf 'one' >"$MEM/a.md"
	session_end
	wrap date '[ "$*" != +%s ] || { echo $(($(/bin/date +%s) + 604800)); exit; }'
	session_end
	eq "$(sent_n)" 2 "sendings a week later"
	session_end
	eq "$(sent_n)" 2 "sendings in the same week"
}

# A file caught in the middle of a write: two readings differ, and nothing is sent.
t_files_half_written() {
	files_setup
	printf 'one' >"$MEM/a.md"
	wrap cat 'case "$*" in */a.md) [ -e "'"$C"'/once" ] || { : >"'"$C"'/once"; exit 0; } ;; esac'
	session_end
	eq "$(notes) $(sent_n)" "1 0" "notes and sendings"
	retry
	flush_fg
	body_is 1 a.md
}

# A folder that gets no answer is not tried again for ten minutes, and the events go on.
t_files_held_back() {
	files_setup
	printf 'one' >"$MEM/a.md"
	printf 503 >"$C/stub/files.status"
	session_end
	flush_fg
	flush_fg
	hook capture <"$C/in"
	settle
	eq "$(sent_n) $(notes) $(count)" "1 1 0" "sendings, notes and events"
	waited
	printf 204 >"$C/stub/files.status"
	flush_fg
	eq "$(sent_n) $(notes)" "2 0" "sendings and notes after ten minutes"
	# Five failed tries: the note goes, and the next session's end leaves another.
	printf 'two' >"$MEM/a.md"
	printf 503 >"$C/stub/files.status"
	session_end
	for n in 2 3 4 5; do
		eq "$(notes)" 1 "notes before try $n"
		waited
		flush_fg
	done
	eq "$(sent_n) $(notes)" "7 0" "sendings and notes after five failures"
	printf 204 >"$C/stub/files.status"
	session_end
	body_is 8 a.md
}

# A flusher that dies over a folder leaves its note to the next one.
t_files_killed() {
	files_setup
	printf 'one' >"$MEM/a.md"
	wrap curl 'case "$*" in *memory-files*) [ -e "'"$C"'/once" ] || { : >"'"$C"'/once"; read -r p _ <"'"$O"'/lock/owner"; kill -9 "$p"; exit; } ;; esac'
	session_end
	[ -e "$O/lock" ] || fail "the flusher was not killed"
	eq "$(sent_n) $(notes)" "0 1" "sendings and notes after the kill"
	flush_fg
	body_is 1 a.md
	eq "$(notes)" 0 "notes at the end"
}

# The hook reads nothing of the folder and waits for no server.
t_files_hook_time() {
	files_setup
	py '
import pathlib, sys
for n in range(100):
    pathlib.Path(sys.argv[1], "%d.md" % n).write_text("x" * 2000)
' "$MEM"
	printf 3 >"$C/stub/files.delay"
	t0=$(ms)
	hook session-end <"$C/in"
	t1=$(ms)
	[ $((t1 - t0)) -lt 1000 ] || fail "the hook took $((t1 - t0)) ms with 100 files and a slow server"
	settle
	eq "$(sent_n)" 1 "sendings"
}

# A session that ends while the folder is on its way leaves a note that the answer must not take with it.
t_files_note_meanwhile() {
	files_setup
	printf 'one' >"$MEM/a.md"
	wrap curl 'case "$*" in *memory-files*) [ -e "'"$C"'/once" ] || { : >"'"$C"'/once"; for d in "'"$S"'"/files/*/taken; do cat "$d" >"${d%/taken}/due"; done; echo two >"'"$MEM"'/a.md"; } ;; esac'
	session_end
	eq "$(notes) $(sent_n)" "0 2" "notes and sendings: the flusher looks once more"
	body_is 2 a.md
}

# ---------------------------------------------------------------- runner

CASES=${CASES:-"
registration version mcp_servers helper_command skill
body_identical envelope order seq_taken seq_bound seq_concurrent pid_reuse id_collision rejected_collision tree_heals
body_write_fail headers_write_fail endpoint options_absent side_duties_fail silent modes real_no_token_argv
facts_repo facts_worktree facts_subdir facts_detached facts_non_git facts_cwd facts_insteadof userinfo encoding
newline dev_root no_git facts_unborn facts_layouts facts_physical facts_physical_newline facts_relative
status_classes curl_exit queue_while_failing no_token token_channel token_forms endpoint_update_fail
endpoint_changed_mid_flush parked_kept park_heals detached real_curl redirect proxy_bypassed no_curl
unanswered_parked unanswered_two unanswered_server_dies unanswered_outage unanswered_store_refuses unanswered_once_a_minute
unanswered_then_answered unanswered_holds unanswered_replayed unanswered_bad_line unanswered_killed unanswered_displaced unanswered_line_stays
unanswered_probe_request
lock_live lock_dead lock_age lock_unreadable lock_stamp lock_killed lock_broken_stops lock_steal renew_race
release_race second_look no_second_look simultaneous prune
stable_copy stable_copy_fails watcher_env_i watcher_no_plugin watcher_path no_root
session_start_no_token session_start_empty_token session_start_token
context_success context_media_type context_fallbacks context_counts context_counts_only_stale context_once_and_queued context_real_timeout context_slow_connection
context_no_token context_cleanup context_token_once
kept_block_stored kept_block_old_server kept_block_none_clears kept_block_forget kept_block_forget_race
kept_block_rejected_token kept_block_pruned kept_block_shown kept_block_never_shown
headers_match_capture headers_json headers_stdin headers_bytes headers_token headers_kb headers_writes_nothing
hostile_git_config
lane lane_session_id lane_queue_time lane_noop_keeps_the_event lane_foreign_owner lane_not_on_mcp
files_sent files_not_sent files_answers files_wait_for_events files_too_large files_unreadable files_worktree files_folder_name
files_note_meanwhile files_event_first files_new_destination files_no_key files_week files_half_written files_held_back files_killed files_hook_time
"}

N=0
OK=0
BAD=0
[ $# -gt 0 ] && CASES=$*
for name in $CASES; do
	N=$((N + 1))
	C=$T/$name
	mkdir -p "$C/home"
	if (cd "$C" && setup_case && "t_$name") >"$C/log" 2>&1; then
		OK=$((OK + 1))
		printf 'ok %d - %s\n' "$N" "$name"
		[ ! -f "$C/skipped" ] || printf '# skipped: %s\n' "$(cat "$C/skipped")"
	else
		BAD=$((BAD + 1))
		printf 'not ok %d - %s\n' "$N" "$name"
		sed 's/^/#   /' "$C/log" | tail -n 20
	fi
	for f in "$C"/stub*.pid; do [ -f "$f" ] && kill "$(cat "$f")" 2>/dev/null; done
	pkill -f "$C/plugin/libexec/me-hook" 2>/dev/null
	[ -f "$C/live.pids" ] && kill $(cat "$C/live.pids") 2>/dev/null
done
printf '# %d ok, %d not ok\n' "$OK" "$BAD"
[ "$BAD" -eq 0 ]
