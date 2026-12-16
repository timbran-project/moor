# Changelog

This changelog records relevant, user-facing changes to mooR: features, significant bug fixes,
compatibility changes, and changes that affect upgrades or operation.

See the [Cowbell changelog](cores/cowbell/ChangeLog.md) for changes to the Cowbell core.

Omit routine internal maintenance, development script fixes, formatting, refactoring, and test-only
changes unless they have a significant user-facing effect. Describe that effect when an entry is
warranted. Not every commit needs an entry.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased 2.1 series (`main` branch)

### Added

- Each release on GitHub now comes with a tarball of the server programs for x86-64 and arm64 Linux,
  for running mooR without containers and without building it. They are the binaries from the
  container image with the debugging information removed, and need glibc 2.35 or newer. Each has a
  checksum and a build attestation.
- `break` and `continue` can name the key variable of a `for value, key in (...)` loop, as well as
  the value variable. ToastStunt allows this, so code that uses it now compiles without changes.

### Changed

- `pcre_replace()` and `pcre_match()` use less temporary memory when a pattern matches many times.
  Both still return the full result.
- The published container images now carry line-number debugging information only, not the full set.
  Crash reports still show the file and line. The programs in an image are less than half the size
  they were.
- Meadow's "Room HUD" setting is removed, and the room panel is always available. It still stays out
  of the way while the narrative shows the room.
- `moor --version` now shows the commit it was built from, as the other server programs do, and
  calls itself `moor`, not `moor-server`.

- The web host no longer rate-limits `/auth/connect` and `/auth/create`. Rate limiting belongs in
  the reverse proxy, and the nginx configurations in `deploy/` now limit both endpoints to 5
  requests a second per client address, with bursts of 10. A configuration that still has a
  `rate_limit` section loads, and a warning says it is ignored. The old limiter, when enabled,
  allowed one request every N seconds instead of N a second.
- Duration settings in the configuration file, such as `checkpoint_interval` and `gc_interval`, no
  longer accept months or years (`1M`, `1y`). Use days or weeks instead (`30d`, `4w`).
- Lists have a new implementation built for how MOO uses them. Short lists, which are most lists,
  are cheaper to build, copy and append to. Editing the middle of a list, or adding to its front, is
  faster for lists of up to a few thousand items and slower for very long ones: two to three times
  slower for a list of 100,000 items. Replacing one item with an equal range, as in `x[n..n] = {v}`,
  now costs about as much as `x[n] = v`. Before, it copied the whole list. Assigning a general
  range, as in `x[m..n] = {v, ...}`, no longer copies the whole list either. The unchanged part of
  the list keeps its storage, so many range edits to a 100,000 item list take about a tenth of the
  time. A middle edit that changes the list's length gains less, about six times. Adding to a long
  list held in a property, as in `p = {@p, v}`, no longer walks the whole list to check that the
  rest is unchanged when the stored list and the new list have the same shape and both start at the
  beginning of their storage. The cost then depends on the blocks around the new item instead of the
  length. Checking a one-item append took about 0.1 µs starting from 32,799 items and 12.6 µs
  starting from 32,800, where the tree gains a level.
- Maps have a new implementation as well. A `for` loop over a map no longer searches for each next
  key, which made loops over large maps slow. Copying a map, reading a key and setting a key are
  cheaper. The order of keys is unchanged.
- Changing a list or map held in a variable, as in `x[i] = v` or `x = {@x, v}`, now edits it in
  place when nothing else refers to it, instead of copying it first. Loops that build or update a
  collection this way run three to four times faster. Existing verbs get the improvement without
  recompilation, and the stored form of a verb is unchanged.
- Strings have a new implementation. Adding to the end of a string held in a variable, as in
  `s = s + x`, and setting one character, as in `s[i] = c`, now edit the string in place when
  nothing else refers to it. Reading a character or a range of an all-ASCII string no longer scans
  it from the start, and copying a string value no longer scans it at all.
- Error guards run faster. Entering a guard for literal error codes or for `ANY` costs less, and so
  does catching an error in a catch expression with no default, such as `` `x.name ! E_PROPNF' ``.
  Existing verbs get the improvement without recompilation.
- The compile error for a `break` or `continue` with a bad loop name now reads
  ``No enclosing loop named `outer` @ 1/25``. It was `Could not find loop with id @ 1/25: outer`,
  and the telnet and web clients each worded it differently. Code that matches on the old text of
  the error from `eval()` or `set_verb_code()` needs updating.
- `age_encrypt()` and `age_decrypt()` now reject a key whose prefix is in the wrong case: an `age1`
  public key written in capital letters, or an `AGE-SECRET-KEY-1` private key written in lower case.
  Such a key counts as an invalid key. Keys from `age_generate_keypair()` are not affected.

### Fixed

- `schedule_stop()` now checks schedule ownership when stopping a schedule created earlier in the
  same uncommitted task, so a non-wizard verb or lowered `set_task_perms()` cannot cancel another
  owner's pending schedule.
- Writing flags or properties to `#-1` or a recycled object (including `.wizard`, `.programmer`,
  `.r`, `.w`, `.f`, `set_player_flag()`, `add_property()`, and `create_at()` with a negative or
  anonymous ID) now fails instead of resurrecting the invalid object or leaving orphan rows behind.
  `verbs()` and `properties()` also now raise `E_INVARG` on invalid objects, and non-wizards can no
  longer change wizard, programmer, or player flags through the world-state API.
- Falling back from `#0:do_command` returning false to ordinary command parsing now restores the
  commanding player's permissions instead of retaining `#0:do_command`'s permissions during object
  matching and command lookup.
- `load_object()` and `reload_object()` now reject a nonexistent location before changing any
  objects.
- Concurrent moves and parent changes can no longer create cycles that hang lookups. If another task
  recycles the destination or parent, the conflicting operation retries instead of leaving a
  reference to a deleted object.
- Telnet players can keep using their connection after the daemon restarts. Previously, commands
  could stop producing output until the player reconnected. Upgrade both the daemon and telnet host.
- `renumber()` no longer undoes a change made earlier in the same task. When a task moved an object
  out of a room, gave an object a new parent with `chparent()`, or changed an object's owner, and
  then renumbered the old room, parent or owner without suspending in between, the object was put
  back: it ended up inside, as a child of, or owned by the renumbered object. `players()` also no
  longer lists an object whose player flag was cleared with `set_player_flag()` earlier in the same
  task.
- `pcre_match()` no longer hangs and runs out of memory on patterns that can match an empty string
  (such as `""` or `"a*"`), and `pcre_replace()` no longer crashes on global empty-match
  replacements in strings with non-ASCII characters (such as `pcre_replace("é", "s//X/g")`).
- `recycle()` no longer hangs when an object's `:recycle()` verb removes `:exitfunc` from, or
  recycles, one of its contents.
- `renumber()` now carries over what it used to leave at the old number. Verbs and properties owned
  by the renumbered object, on any object, are owned by the new number, as in LambdaMOO. The
  object's `last_move` follows it, and the `last_move` of objects that last left it names the new
  number. `clear_property()` on a renumbered object that defines the property raises `E_INVARG`
  again. Before, it succeeded and the property read as having no value. `renumber()` also raises
  `E_INVARG` for an anonymous object or a negative target, and renumbering a UUID object in a world
  with no numbered objects gives `#0`. Before, it gave `#-1` and made `valid(#-1)` true.
- A line sent while a task is between one `read()` and the next no longer runs as a command. The
  telnet and web hosts used to stop holding lines 10 seconds after a command started, or as soon as
  any earlier task of the connection ended, so a verb that reads many lines could lose some to the
  command parser. The hosts now hold lines until the task that was given a command or a `read()`
  answer stops running. This also covers a background task that reads. A line no longer waits for an
  out-of-band command on telnet (#677).
- Task outcome events now reach a client in order with the task's output and input requests. A
  client is also sent a "suspended" outcome when its task waits in `read()`, and the next outcome of
  a task whose `read()` it answered, which names the answered request. The web SDK's event stream
  client uses this to hold lines the same way the hosts do. Upgrade the hosts and the web client
  together with the daemon.
- `move()` now raises `E_INVARG` when the object to move is not valid, or when the destination is
  neither valid nor `#-1`, as LambdaMOO does. Before, a wizard-permission call such as
  `move(#-1, room)` succeeded and left `#-1` in the room's `contents`, so verbs that loop over
  `contents` failed with `E_INVIND`. When an existing database is opened, entries left by earlier
  versions are removed, and objects whose location does not exist are moved to `#-1`. The server log
  reports how many were repaired (#680).
- Objdef checkpoints now warn and use a safe filename or directory when an object's export metadata
  would write outside the export directory or overwrite another object. Hierarchies such as
  `"areas/lobby"` still work.
- Checkpoint exports now read directly from the published in-memory world state instead of holding a
  Fjall storage snapshot. Long exports no longer pin old Fjall journals and data files or inflate
  disk usage while writes continue (#672).
- `recycle()`, `delete_property()` and `chparent()` now remove the stored data they used to leave
  behind: a recycled object's verb code and its own values for inherited properties, a deleted
  property's values and permissions on every object that had it, and what a reparented object and
  its descendants stored for properties of ancestors they no longer have. An object created later at
  a recycled number could pick up the old object's property values. Data already left behind in an
  existing database is not cleaned up.
- `chparent()` no longer brings old property values back. When an object moved away from a parent
  and later returned under it, the values and permissions it once had for that parent's properties
  reappeared. They are now discarded on the first move, as in LambdaMOO, and the properties are
  inherited clear on return. Properties from ancestors that the old and new parent share keep their
  values.
- MOO comparisons now treat negative object numbers as less than zero. For example, `#-1 < #0` now
  returns true. Map key order is unchanged.
- `toliteral()` now writes the `#` on a flyweight whose delegate is a UUID object, as in
  `<#048D05-1234567890, ...>`. Previously the output left the `#` off and could not be parsed back.
- In verbs without the debug flag (`!d`), failed index, range, property and flyweight expressions
  now return an error value without crashing the task. Failed nested assignments no longer insert
  map entries or override inherited properties.
- Textdump import no longer sets the `d` (debug) flag on writable (`+w`) verbs that were not marked
  debug. `VF_DEBUG` was defined as decimal `10` (`8 | 2`) instead of octal `010` (`8`).
- `break` and `continue` in the wrong place now give a compile error. This covers one outside any
  loop, one whose label names a variable that is not a loop, as in
  `x = 1; while (1) continue x; endwhile`, and one inside a `fork` or `fn` that tries to leave a
  loop around it. Before, the first two crashed the compiler, and the third compiled into code that
  jumped to the wrong place.
- The daemon keeps answering hosts after a crash while handling a request. Before, each such crash
  ended one of the threads that answer hosts, and after enough of them (seven by default) the daemon
  kept running but answered nothing until it was restarted. The request that crashed now gets an
  internal error reply, and the crash is logged.
- List properties now preserve case-only edits across restarts when the same transaction also
  appends an item. Previously, changing `"Ada"` to `"ADA"` and then appending could restore `"Ada"`
  after restart.
- `boot_player()` now cancels only the target player's other active tasks. Previously, it could
  interrupt other players' tasks when someone logged out.
- Pressing Enter in Meadow's login form no longer logs in twice. The second login made an extra
  connection on the server and ran the world's connect hooks a second time.
- Meadow no longer shows an empty screen on a first login, or after a reload when history is off or
  not yet set up. The room panel now appears whenever the narrative has no description of the room
  you are in. Before, it only appeared after a description had scrolled out of view.
- A guard whose error codes include a value that is not an error, such as `` `x ! c' `` with `c` set
  to a number, no longer panics the task. As in LambdaMOO, such a value matches no error.
- A `try` statement no longer loses its earlier `except` arms when a later arm's error codes contain
  a catch expression, such as ``except (`x ! E_RANGE => E_TYPE')``. Before, errors meant for the
  earlier arms were not caught.
- `ctime()` no longer crashes the server when the host's timezone cannot be found or is not
  recognized. It now uses UTC in that case. The timezone abbreviation now matches the time shown:
  before, the time followed `TZ` while the abbreviation came from the system setting, and near a
  daylight saving change the abbreviation could be wrong. A time too large to represent now raises
  `E_INVARG`.
- `GET /auth/validate` no longer opens and closes a connection to check a token. When a player had
  no other connection, as when a browser came back after its connection expired, closing it was
  their last disconnection, so the world ran its disconnect hooks and could announce that the player
  had left just as they returned. Meadow checks its token on every page load and after a failed
  reconnect. The check now uses a new `ValidateAuth` request that runs no hooks.

## Unreleased 2.0 series (`v2.0-release` branch)

- Output a task sends before a `commit()`, `suspend(0)` or `fork` is delivered when that boundary
  commits. Before, it waited for the task's end, and a conflict retry after the boundary threw it
  away, so players silently missed lines that had already happened.
- Every reply for a task that ran (eval, verb calls, captured commands, web hooks, and the task
  events a connected client receives) now carries the task's outcome: how it ended (completed,
  suspended, aborted and why, or result lost) and whether its last transaction was kept. As in
  LambdaMOO, a task that ends in an uncaught error or runs out of ticks keeps its changes, which
  replies used to report only as an error. A call cut off at its deadline now says so instead of
  looking like the task's own time limit, and a task whose result is lost after committing is
  reported as kept rather than as an internal error. An error reply now always means no task ran.
- The HTTP API answers code that does not compile with status 422 and code `compilation_error`, with
  the compiler's diagnostics in `compile_error`, instead of status 200.
- Hosts and the daemon must run the same version: their RPC messages changed.
- A task that kills itself with `kill_task(task_id())` now keeps the changes it made, as in
  LambdaMOO. They were rolled back before. Killing a suspended task, or one running in another
  thread, is unchanged.
- `mootop` shows, live, which verbs, builtins and tasks are using a running server's CPU, and can
  record a session and print a report from it later. Its other views show what the daemon's own
  metrics mean: an overview with warnings, the scheduler, the database, and RPC queues and call
  pools, read from the daemon while attached, without a metrics file. It reads new USDT probes in
  the server through bpftrace, so it needs Linux and root. When nothing is attached, the probes add
  a few instructions per verb call and no measurable time. Build it with
  `cargo build --release -p mootop`. See "Watching a Server with mootop" in the book.
- The daemon's connection registry keeps its state in memory and writes it to disk from a thread of
  its own, so looking up a player's connections, which every event sent to a player and every
  `connection()` and `connections()` does, no longer takes a lock, reads the database, or waits
  behind a player connecting, a ping or a flush, and nothing a session or a request does waits on
  the disk. Changes reach the disk within a second, and connection objects are reserved on disk in
  blocks before they're handed out, so none is handed out twice even after a crash. Connections
  restored when the daemon restarts are given the usual time to answer a ping rather than expiring
  at the first check, which dropped those whose last ping on disk was more than 30 seconds old. A
  connection logged in again as another player is no longer also left among the first player's
  connections. The database is one table of clients instead of five kept in step by hand; one in the
  earlier layout is migrated when the daemon starts, and records that don't decode, aren't
  connections, or claim a connection another has are dropped then rather than left to a periodic
  prune.

- `--metrics-file` makes the server write its metrics to a file in the Prometheus text format every
  10 seconds, or as often as `--metrics-interval-seconds` sets. Serve the file with node_exporter or
  a web server for Prometheus or vmagent to scrape. It includes timing histograms and cache sizes
  that the counter builtins do not show. See "Metrics File" in the server configuration chapter.
- The entry counts from `property_cache_stats()`, `verb_cache_stats()`, `ancestry_cache_stats()` and
  `log_cache_stats()`, and the global `live_slots` from `program_cache_stats()`, are now the caches'
  current sizes. They used to grow without limit, because entries added by transactions and tasks
  that had finished were never subtracted.
- `db_counters()` and the daemon's performance counters report database timings correctly when
  `--perf-timing-hot-path-shift` or `--perf-timing-enabled` is set. Before, the database sampled at
  the default rate but its timings were scaled for the configured one, so they could read 64 times
  too low, or 0.
- The daemon logs a warning when RPC requests wait over a second for a worker, then at most once
  every 30 seconds while that continues, and a line when it clears. Dropped requests are counted in
  those lines instead of being logged one by one.
- `--rpc-workers` now sets the daemon's RPC worker count, 7 by default. `--num-io-threads` only sets
  ZeroMQ IO threads. It used to set both, so if you raised it to get more workers, set
  `--rpc-workers` instead.
- The single-process `moor` binary no longer blocks its async threads on slow calls. Web API calls
  and logins that wait on a task no longer delay other players, as with the separate daemon and
  hosts.
- Webhooks sent without credentials have their own limit of 16 waiting at once, set with
  `--max-webhook-calls`, so they can't crowd out web API calls. Past that, the web host returns
  HTTP 503. The web host does not rate limit webhooks, so do that in your proxy if they are publicly
  reachable.
- Logins no longer hold an RPC worker while their verbs run, so a slow or suspended login verb no
  longer delays other players. A login verb now has to finish within
  `--max-capture-deadline-seconds`, 60 seconds by default; it used to have no limit. Logins and
  welcome messages share their own limit of 16 running at once, set with `--max-pending-logins`,
  because anyone can start one without credentials. Past that, telnet shows a busy message and the
  web host returns HTTP 503.
- Web API calls, batch requests and webhooks that wait on a task no longer hold an RPC worker while
  it runs, so slow calls, such as a bot waiting on an outside service, no longer delay typed
  commands. Up to 256 may wait at once, set with `--max-captured-calls`. Past that, the daemon
  refuses a call with a new `ServerBusy` error, which the web host returns as HTTP 503. Hosts should
  be upgraded with the daemon, because older hosts can't decode this error.
- The daemon gives each RPC request to the next free worker, so one slow call no longer delays
  requests while other workers are idle. Pongs get their own thread, so sessions and hosts survive
  slow calls even when every worker is busy. `--num-io-threads` sets the worker count as before.
- A typed command or login now waits up to 2 minutes for a busy daemon, so players see lag instead
  of an error. `--rpc-player-request-timeout-ms` on the hosts changes this wait, and -1 waits
  forever. If it still gets no answer, telnet shows
  `The server is busy. Your command may not have run.` and keeps the session, which it used to end.
- Telnet and web sessions no longer end when one pong to the daemon fails, which dropped players
  while the daemon was busy. A failed pong is now logged, and the session ends only if the daemon
  has already dropped the connection. Slow pongs also no longer delay a session's input and output.
  Telnet sessions now end if the client refuses output for 30 seconds.
- The daemon notices a connected task's result without waiting for another task to finish. A result
  could be delayed by almost a second, which held back the next telnet command.
- The task pool and thread pinning now use only the CPUs the daemon may run on. In a container they
  used to read the whole host's CPUs, so a daemon limited to 8 of 80 CPUs ran 80 task workers and
  logged failures pinning threads to CPUs it couldn't use. A CPU quota also limits the pool.
- The compiler reports a parse error for a non-ASCII character outside a string or comment, such as
  `é = 1;`. It used to panic.
- Added the wizard-only `task_local()` and `set_task_local()` from ToastStunt, for a value shared by
  every verb in a task. The value survives suspends and restarts and returns to its last committed
  state on a conflict retry. A forked task starts with an empty map. Existing saved tasks still
  load.
- Suspended tasks restored at startup keep their saved copies until they wake. They had none until
  the next clean shutdown, so a crash soon after a restart lost them however long they had been
  waiting, and a restored one-shot schedule firing would fire again.
- Suspending a task no longer writes it to the tasks database at once, which took about 17% of the
  daemon's CPU in a test with many tasks looping on `task_recv()`, while holding the scheduler's
  lock. A task waiting on its mailbox or a timer is saved after 1 second, by a separate thread, and
  one that wakes sooner is never written. A crash can now lose tasks that began waiting within about
  the last 1.25 seconds, or other waits within about the last quarter second. A one-shot schedule
  whose firing is lost this way fires again after the restart, repeating any work it had committed.
  A clean shutdown saves them all. Existing saved tasks still load.
- ZeroMQ hosts share RPC sockets across sessions and limit concurrent calls and queue waits.
  Long-running calls reuse sockets. Session pongs and the host's own registration and pongs each use
  reserved sockets and their own queue, which the host creates before accepting sessions and retains
  between calls. CLI and YAML settings control these limits and the ZeroMQ context limit, now 4096
  by default. RPC overload returns a recoverable error instead of opening sockets without a limit.
- Meadow draws the room panel from the document Cowbell sends, which keeps list numbering, table
  alignment and captions, task checkboxes and strikethrough that the HTML body lost. It uses the
  rendered body if the document is missing or not valid.
- `term_match()` takes a list of binding maps as well as one, matching each against every value, so
  a list of partial answers can be joined with a list of records in one call. `term_query()` finds
  facts through an index on their first two elements instead of trying every fact for every goal,
  and with `['constraints -> true]` its goals can compare bound values with `'lt`, `'le`, `'gt`,
  `'ge`, `'eq` and `'ne`. Both take `['return -> 'detail]` to return their answers with whether
  `max_solutions` cut the search short.
- A lambda with no parameters, such as `{} => x`, can read variables declared in an enclosing `for`,
  `if`, `try` or `begin` block. It did not capture them, and calling it aborted the task. Verbs
  compiled before this fix keep the old code until they are compiled again.
- A system handler's output for its caller reaches the host. When a host invokes a system handler
  for a player, what the handler `notify()`s or presents to that player now comes back in the reply,
  for the host to deliver; it was dropped. Hosts and daemons without the reply's new `output` field
  ignore it.
- A captured call or system handler can run on a transient connection, so that output a verb
  addresses to its player's connections, rather than to the player, reaches its caller. Captured
  calls run with no connection: `connection()` raised `E_INVARG` and `connections()` was empty, so a
  verb that sends to connections, to render each one's copy for what it displays or to answer only
  the one that asked, sent nothing. Cowbell's `tell` and `inform_*` are examples. A request whose
  `CaptureOutputInvocation` or `InvokeSystemHandler` carries a `transient_connection`, with the
  content types the caller renders, runs on a connection opened for it. `connection()` returns it,
  `connections()` lists it with the player's own, and what is sent to it comes back with the call's
  output. What goes to the player's other connections is delivered to them as usual. It closes when
  the call finishes; a forked task doesn't have it, but still finds the player's registered
  connections. Without the field, captured calls run with no connection as before, and older daemons
  ignore it.
- `suspend_if_needed()` also commits when the task is close to its time limit, not only its tick
  limit, so work that is slow per tick no longer runs out of time. A second argument sets how many
  seconds to keep in reserve (default one second, or half the limit if shorter), and a third,
  `"both"`, `"ticks"` or `"time"`, which limits to watch.
- The `trace_events` build feature and the daemon's and `moor` server's `--trace-output` option are
  gone, with the Chrome trace output they wrote, the `TRACE_EVENTS` Docker build argument, and the
  traced bacon jobs, npm scripts and Compose override. The feature was no longer maintained, and
  builds with every feature on, such as CI's, logged a warning for every traced event.
- Signing in with an external OAuth2 provider shows why an account could not be created or linked,
  such as a name that is already taken, using the reason the core gives. It said only
  "Authentication failed".
- JSON booleans from web clients, in structured actions and client data, follow the server's
  `use_boolean_returns`. They became `1` and `0` even on servers that return booleans as `true` and
  `false`.
- A list comprehension's variable is its own. A verb that used the same name earlier, such as in a
  `for` loop, failed to compile with "Duplicate variable in scope"; it now compiles, and the outer
  variable keeps its value. What a comprehension ranges over is read before its variable exists, so
  `{x * 2 for x in (x)}` reads the outer `x`.
- A refused login can tell the host why. When the core's login verb returns a string instead of a
  player, the daemon passes it on as the login result's new `reason`, so a host can show it, such as
  a name that is already taken. Hosts and daemons without the field ignore it.
- A lambda captures the variables it calls through. A lambda that called another held in an outer
  variable, such as `{y} => g(y)` or `{y} => handlers[i](y)`, raised `E_VARNF` for that variable
  when it ran. Verbs written that way work once recompiled; verbs that work today are unchanged.
- The new `moor-native-verb` crate and its C header, which native verb libraries use, are licensed
  under the GNU Lesser General Public License, version 3 or later. The new mooR Native Verb Library
  Exception (`NATIVE-VERB-EXCEPTION.md`) lets a native verb library that uses only them be
  distributed under its own license. mooR itself remains under the AGPL.
- Native verbs: a verb can run a function from a native library at native speed. They are off unless
  the daemon is started with `--native-library PATH` (or `runtime.native_libraries`); it loads those
  libraries at startup and only their declared functions can be bound. Only wizards can bind a verb,
  with `set_verb_native()`; `verb_native()` and `native_libraries()` show bindings and what is
  loaded. Objdef files declare one on a single line, as
  `native NAME owner: OWNER "library" "function"`. A native verb runs as its owner, reads and
  changes the world through permission-checked functions, and can call verbs and builtins and carry
  on with their results. Its values stay in the daemon, read and made through a C interface
  (`moor_native.h`), so libraries can be written in C or, with the `moor-native-verb` crate, Rust.
  Existing databases are unchanged.
- Add `binary_pack()`, `binary_unpack()`, `binary_field()`, `binary_set_field()` and
  `binary_set_fields()` for unsigned integers packed into binary values at a fixed width of 1 to 32
  bits. MOO code can read and change compact grids, bitmaps and palette indices without working bit
  by bit.
- `objects_with_metadata(key, value)` answers from an index of metadata values rather than scanning
  every metadata row, so tagging objects with metadata and finding them by tag stays fast as a world
  grows. The index is built in memory at startup; the database format is unchanged.
- Errors order by code, then by attached value, as `==` compares them; the message never counts. A
  map keyed by `E_PERM` now finds an `E_PERM` that carries a message, and `<` on errors no longer
  puts one with a message after other codes.
- Maps keep an integer and a float as different keys, as `==` does: a map keyed by `1` no longer
  finds `1.0`, and can hold both. A stored map never held both, so existing databases load
  unchanged.
- Maps treat `-0.0` and `0.0` as the same key, as `==` already does. Before, a map keyed by `0.0`
  did not find `-0.0`, and a map could hold both. A stored map with both keys loads with one,
  keeping the later entry.
- Objdef reviews leave locations that changed in the world alone: a location row appears only when
  source moved an object that has not moved since, and never for a player. Players walking around no
  longer show up in every update.
- Verb code in objdef source can name a package's object constants qualified, such as
  `core::ROOT:name()`. They compile to object literals, and exporting writes object literals that a
  package constant binds as their qualified names. Outside objdef source, `pkg::NAME` is refused.
- Objdef reviews report `bindings`, the qualified constants of the packages the reviewed source
  declares, so a source tree that builds on another can be given that tree's bindings. Objects a
  review creates record their package in `objdef_package` metadata, so an export writes them to that
  package's directory.
- Objdef reviews can change an installed object's parent or location. With `attribute` in the
  request's `fields`, a review shows a row for each changed parent or location, compared with the
  accepted value like a program. A parent change that would delete property values set on the object
  or its descendants is refused; one that the same source restores, by defining the property on the
  object itself, applies together with that property.
- `preview_objdef_changes()` and `apply_objdef_changes()` read a source unit labelled
  `<dir>/package.moo` as the package of the units under `<dir>/`, so source split into packages
  resolves each file's bare names in its own package. A package record's bindings recorded under
  bare names keep working: each moves to the qualified name of the package that defines it.
- `objects_with_metadata(key [, value])` returns the objects that have an object metadata key, or
  that have it set to a given value, leaving out objects the caller may not read.
- Objdef directories can be packages. A `package.moo`, declaring the package's name, its
  `objdef_version` and the packages it depends on, replaces `constants.moo`; the package's constants
  are then written bare inside it and as `package::NAME` from other packages. A directory holding
  several packages imports as one world, and export writes such a world back one directory per
  package. Directories without `package.moo` import and export exactly as before. A running world
  can put objects into a package by setting their `objdef_package` metadata; its next export writes
  them as that package.
- `noise_2d(x, y, seed [, options])` returns smooth seeded 2D simplex noise, `noise_grid()` samples
  it over a grid in one call, and `random_at(seed, coordinates [, max])` returns a random number
  fixed by its inputs. They are for generating terrain, maps and other content that must come out
  the same every time; their results do not change between platforms or releases.

- Listeners have a kind, such as `"telnet"` for the telnet host or `"http"` for the web host, in
  place of a fixed set of host types. Each host declares the kinds it can open, so one host can
  serve several, and new hosts need no schema change. `listen()` takes a `"kind"` option, such as
  `listen(#0, 7777, ["kind" -> "http"])`, and defaults to `"telnet"`. `unlisten(port, kind)` now
  uses its second argument; it was ignored before. `listeners()` entries gain the kind as a fourth
  element. The web host registers its listener as `"http"`, so a `listen()` meant for the telnet
  host no longer asks the web host to bind the same port. The RPC between the daemon and hosts
  changes, so upgrade the daemon and all hosts together.

- Web clients can send structured data to `do_client_data`, as telnet clients do with GMCP. A
  WebSocket binary frame `0x05` followed by a JSON object `{"kind": "...", "payload": ...}` or a
  FlatBuffers `ClientDataMessage` arrives as `do_client_data(connection, 'web, kind, payload)`, and
  so do messages on the client's WebRTC data channel. The channel's sub-protocol chooses its format
  in both directions: `moor.json`, or `moor.fb` (the default). The web host's `--client-data-rate`
  setting limits each connection, at 50 messages per second by default. When a data channel opens,
  the connection gains the `'realtime` attribute, and `do_client_data` receives
  `('client, "attributes", ['realtime -> true])`; when it closes, the attribute is removed and
  reported as `#-1`, as telnet reports its protocols.

- `emit_data()` takes a list of recipients and an optional options map. With `['ephemeral -> true]`,
  the event is never written to the event log and is delivered best-effort over the fastest
  transport each connection has: a web client's WebRTC data channel when it is open, otherwise the
  WebSocket. They are not queued for acknowledgement, so they are never replayed after a reconnect
  and do not count toward the backlog that disconnects a slow client. Ephemeral events are
  latest-wins: a newer one with the same namespace and kind replaces an undelivered older one for
  the same recipient, within a task and while the data channel or WebSocket is congested. SSE
  clients receive them as `ephemeral` events, with no id. Only ephemeral events use the data
  channel, so the web host's `webrtc.realtime_domains` setting and `--webrtc-realtime-domains` flag
  are removed.

- WebRTC data channels in the web host use `str0m` on one shared UDP endpoint. Open the single
  `webrtc.udp_listen` port (default `0.0.0.0:7882`), and set `webrtc.advertised_ips` when clients
  reach the host on another address, such as behind NAT or in a container. The server answers as
  ICE-lite with its candidates in the SDP answer, so `webrtc.ice_servers`, `webrtc.ordered`, and
  `webrtc.max_retransmits` are gone. Server sends now honor the ordering and reliability the client
  chose for its channel.

- The daemon and the combined `moor` server accept `--startup-config FILE` to pass a JSON object to
  `#0:server_started` on each startup. Startup fails if the configured hook fails or times out.
  Cowbell uses this for LLM setup from the development launcher.

- The daemon writes a checkpoint at startup again when an export directory and interval are set. The
  checkpoint loop now starts after the scheduler, so the first request no longer fails with
  "Scheduler not responding" and leaves the world without a checkpoint for a full interval.

- Term matching and query builtins accept a `case_sensitive` option. It preserves string case in
  matches, repeated bindings, and duplicate removal. Existing calls keep their current behavior.

- Cowbell change reviews preserve decisions and drafts when groups or policy change. Refresh keeps
  unaffected decisions and retains changed drafts for another check. Apply summaries cover every
  selected effect. Administrators can finish partial reviews without accepting deferred changes, and
  retained results include all decisions through pagination.

- `command_words()` exposes decoded command words and original character positions.
  `parse_command()` also returns raw object argument slices and spans. Quoted words no longer act as
  prepositions, empty quoted arguments are retained, and whitespace consistently separates command
  words.
- `complex_match()` and `complex_matches()` select ordinals across the same match tiers. Exact names
  such as `second floor` take precedence over ordinal syntax.

### Changed

- Updated the ZeroMQ bindings to r0z 0.2, removing the yanked ZIP 8 build dependency while retaining
  CURVE encryption. Custom sodium installations now require `SODIUM_INCLUDE_DIR` alongside
  `SODIUM_LIB_DIR`; shared sodium builds are rejected.

- Updated rustls to 0.23.46 to address four upstream TLS security advisories.

- Web-host returns HTTP 422 for rejected verb source, 403 for programming permission errors, and 404
  for missing verbs. JSON and FlatBuffer responses retain compiler diagnostics. Meadow displays
  those diagnostics on error responses.

- Web MCP omits account passwords from resources and isolates tool catalogs by world and account.
  Tool failures are reported as errors. Commands wait for completion and report uncertain outcomes
  after timeout or disconnection instead of reporting success.

- Removed the native `moor-mcp-host` binary. MCP clients use `moor-web-mcp` through web-host with
  configured MOO accounts.

- Cowbell LLM wearables isolate each interaction and keep prompts and private output on its
  initiating connection. Stop and reset cancel pending input and model work. Interactions have a
  total deadline. Visor approval applies only to one operation type and target within the current
  interaction, and changed previews require another decision.

- Cowbell no longer requires a group for local edits or already-installed code just because the same
  review contains new additions. Explicitly declared groups still apply together.

- Meadow starts configured change management with **Check for updates**. Reviews support search
  across all pages, compact rows with one status per item, and a separate code view on narrow
  screens. Minimize and close controls sit in the title bar. Minimizing preserves unsaved drafts.
  Apply confirmation shows exact effects for the entire review. Results include every decision, and
  partial reviews can finish without accepting deferred changes.

- Cowbell supports the complete change-review workflow over plain telnet. Commands remember the
  displayed review, compare code, save multiline drafts, and show planned effects before apply.
  Drafts survive cancellation and reconnect. Commands also expose recovery, history, partial-review
  completion, and retry after a failed fetch.

- Cowbell exposes guarded change management through web MCP and its internal LLM agents. Tools
  return structured results, preserve edited source, and report compiler errors and committed
  outcomes.

- Cowbell change reviews can create objects at explicitly chosen IDs. Preview reserves no IDs, and
  apply rejects occupied addresses. New objects and their initial contents commit with their change
  groups without running initialization verbs. Package rules distinguish complete and partial
  source. Omitted members remain installed.

- Cowbell change groups can create properties with an explicitly approved initial value. Existing
  values stay unchanged. Adding a property to a parent requires permission for its descendants to
  inherit it. Meadow and terminal reviews show these choices before apply.

- Cowbell change reviews can add verbs to existing managed objects. Administrators declare groups
  for programs and the helpers they require. Apply rejects incomplete groups and conflicting verb
  names. Meadow and `help @changes` explain grouping, selection, and recovery.

- Cowbell change reviews can verify historical objdefs from an upload or the accepted Git commit.
  Meadow shows the accepted baseline beside local and upstream code, with a separate edited result.
  Accepted program baselines retain source provenance, including when local or edited code is kept.

- Meadow change reviews show source provenance, unsupported changes, and committed outcomes.
  Compiler markers return when an invalid saved draft is reopened. Review controls follow service
  capabilities, and reconnect preserves unsaved drafts while checking current review state.

- Meadow's Changes workspace discovers compatible core services and provides package creation,
  upstream configuration, Git/HTTP fetches, source uploads, and baseline adoption. Administrators
  can reopen saved reviews, discard pending reviews, and view retained completed reviews. Cowbell
  exposes completion history under the same authorization rules as individual receipts.

- The Cowbell Docker launcher starts HTTP and Git workers and accepts `--core`, `--git-upstream`,
  and `--baseline-objdef-dir`. Baseline preparation applies only to fresh imports. Existing
  databases retain their baselines and package configuration on restart.

- The single-process `moor` server supports read-only Git worker requests with `--enable-git-worker`
  or `services.git_worker.enabled`. Requests use isolated child processes with configurable resource
  limits. Separate worker enrollment is not required.

- Change reviews now let you browse local-only objects and verbs, including their source, and
  inspect property and object-attribute differences. Import preparation records ancestor hashes for
  those fields so Meadow can group their local edits, upstream edits, and conflicts with verb
  changes. These additional comparisons are read-only; applying changes still updates existing verb
  programs.

- `moor`, `moor-daemon`, `moorc`, and `scripts/dev.sh` accept `--git-upstream origin/main` to
  prepare program baselines from the common ancestor of the checkout and a locally available
  upstream branch while installing the working files as live code. `--baseline-objdef-dir` accepts
  an explicitly supplied base without Git. Prepared baselines survive export and import; Git
  preparation also records the source revisions. Server startup prepares baselines only when
  importing a new database; existing databases are left unchanged.
- Ordinary objdef directory imports preserve supplied baselines but no longer invent missing ones
  from the imported programs. Prepare an upstream baseline or explicitly adopt one before applying
  updates to an installation without tracking metadata.

- Cowbell and Snore now present upstream updates as `@changes fetch`, review, and apply. Commands
  explain review IDs and next steps, and background fetch/apply results are reported automatically
  to the requesting player. Diff output summarizes changes, hides unchanged programs, and uses
  object/verb names and short row numbers. Package objects and installed verbs with no matching
  upstream definition are reported separately and preserved during program updates. Cowbell uses a
  short overview and a dedicated code review in Meadow. Review links open program differences, with
  choices to keep local code, use upstream code, or edit a proposal before applying. Accepted source
  is compared when one of the programs matches its baseline hash. System objects use their `$name`
  references. Usage links prompt for arguments and show command syntax; overview and background
  status messages use inset styling. In Meadow, Cowbell replaces pulsing fetch/apply progress with
  the result on the initiating connection. Review actions show their command beneath the label.
  Direct authenticated API calls retain administrator permission checks. Meadow also lists package
  objects and verbs absent from the fetched source. Source information and upgrade checks are
  available through `@changes details`. Both cores keep the command reference in `help @changes`.
  Missing generation arguments report the required command instead of repeating a help page.

- `dump_object()` and `moorc` can omit accepted-baseline annotations with `include_baselines` set to
  false. Core source rebuilds use this option. Backup and checkpoint exports retain baselines by
  default.

- `load_object()` and `reload_object()` now take source plus one options map and return an object.
  Use `target`, `constants`, and load-only `allocation`. Removed conflict controls now fail
  explicitly; use `preview_objdef_changes()` for review. Merge preserves omitted attributes, and
  reload requires an existing target. Replacement clears absent members and ordinary metadata, and
  recreates verbs in source order. Direct input cannot supply accepted-baseline metadata.

### Added

`moor-git-worker`:

- Add a standalone Git worker for refs, directory listings, file reads, and complete directory
  snapshots over HTTP(S). Results identify the resolved commit and preserve binary file contents.
  Requests have configurable byte, entry, memory, concurrency, and time limits.

`Cowbell`:

- Add Git sources to `@changes`, with wizard-only fetching and saved commit provenance. Apply uses
  the reviewed source even if a branch moves. New imports configure Cowbell's upstream to the mooR
  repository, `refs/heads/main`, under `cores/cowbell/src`. Existing package settings are preserved.
- Add `$git` repository access with wizard-only network operations. Repository, snapshot, and entry
  flyweights support commit-pinned reads, local lookup, exact binary contents, and explicit UTF-8
  decoding.
- Show native schedules in `@ps`. Add `@schedules` for listing, `@schedule ID` for diagnostics, and
  `@stop-schedule ID` (`@kill-schedule`) for stopping future firings. Programmers manage their own
  schedules; wizards can manage all owners. Running firings remain separate tasks controlled by
  `@kill`.

`moor-emh`:

- Add an `export DIRECTORY` command that writes a complete database snapshot as objdef files and
  only moves the output from its `.in-progress` path after the export succeeds.

`kernel`:

- Add `@changes` to Cowbell and Snore for saved program reviews, conflict choices, validated drafts,
  guarded apply, and recovery. Both expose a versioned `$change_manager` API. HTTP staging uses a
  bounded UTF-8 text bundle. Each core declares its default package bindings in source.
- Bound curl-worker response bodies to 16 MiB by default and requests to 30 seconds unless a timeout
  is supplied. Optional HTTP settings select a smaller byte limit, strict UTF-8, and effective URL.
- Add `apply_objdef_changes()` for guarded program updates and metadata-only adoption. Apply checks
  original review evidence and validated drafts before writing programs and baselines together.
  Objdef import derives missing program baselines and preserves supplied baselines on restore.

- Add `preview_objdef_changes()` for read-only program comparison and edited-draft validation.
  Reports include field fingerprints, target identity guards, and per-row eligibility.

- Native scheduled tasks: `schedule_at(obj, verb, when [, args] [, options])` and
  `schedule_every(obj, verb, interval [, args] [, options])` arrange for a verb to run later, once
  or on a drift-free cadence, with each firing a fresh background task and no task suspended in
  between. Schedules are persisted in the tasks database (a new `schedules` keyspace; ids are stable
  across restart and never reused, the allocator's high-water mark being kept in a `tasks_meta`
  keyspace), are GC roots for anonymous objects, and are created/cancelled on the calling task's
  commit like `task_send`. The verb must be executable by the creator, checked at creation and again
  at each firing. Options: `adaptive` return-value protocol, `catchup` (`skip`/`once`/`all`),
  `overlap` (`skip`/`queue`/`concurrent`), `jitter`, `max_faults`, `pass_elapsed`, `state`,
  `persist`, `player`. Companions: `schedule_stop(id)` (returns `false`, never raises, for a stale
  id), `schedule_valid(id)`, `schedule_info(id)`, `schedules([owner])`, `schedules_for(target)`. The
  fired verb sees the schedule's creator as `caller` and `caller_perms()`; its `player` (the target,
  or the `player` option) must be an object the creator controls. A retired schedule stays visible
  to `schedule_info()` for 60 seconds, or until it is stopped, and is then dropped. Deadlines past
  Unix time `18446744073` (the 64-bit nanosecond limit of the store) are `E_INVARG` at creation, and
  a schedule whose next deadline would pass it retires with `deadline_out_of_range`. Book chapter:
  _Scheduled Tasks_.
- A task's transaction-retry counter is reset after every successful transaction boundary
  (`suspend`, `commit`, `read`, `task_recv`, fork dispatch). Previously it only ever incremented, so
  a long-lived loop that hit an occasional conflict would eventually abort with "Task retry limit
  exhausted" no matter how many boundaries it had committed in between.
- New algorithm builtins in `bf_algorithms.rs` for bounded searches over caller-supplied MOO values:
  - `grid_astar(width, height, start_x, start_y, goal_x, goal_y, tile_map, solid_tiles [, options])`
    performs server-side A* pathfinding over a flat tile map, with options for 4- or 8-directional
    movement, corner cutting, return shape, and node limits.
  - `grid_line(width, height, x0, y0, x1, y1)` returns an inclusive Bresenham line over grid
    coordinates.
  - `grid_los(width, height, x0, y0, x1, y1, tile_map, solid_tiles)` checks line of sight across
    walkable tiles.
  - `grid_reachable(width, height, start_x, start_y, tile_map, solid_tiles [, options])` and
    `grid_flood(width, height, start_x, start_y, tile_map, solid_tiles [, options])` perform bounded
    flood searches over tile maps.
  - `graph_shortest_path(edges, from, to [, options])`, `graph_reachable(edges, from [, options])`,
    and `graph_topsort(edges [, options])` operate on caller-supplied directed edge lists.
- New `fromliteral()` builtin for parsing one MOO literal value from a string without evaluating MOO
  code
- New `encode_cbor()` and `decode_cbor()` builtins for serializing MOO values to and from mooR's
  canonical CBOR binary representation. This representation is intended for compact value
  round-trips, external storage, and value fingerprints; lambdas are not currently supported.
- New `value_diff()` and `value_diff3()` builtins for bounded structural comparison of MOO values,
  including list/map/flyweight diffs, optional inline atom values, and conservative three-way
  conflict detection for package and commit-time tooling.
- New entity-state hash builtins for package and tooling code that needs stable fingerprints of
  object attributes, metadata, property values/info/metadata, and verb code/info/metadata:
  `object_attrs_hash()`, `object_metadata_hash()`, `property_value_hash()`, `property_info_hash()`,
  `property_metadata_hash()`, `verb_code_hash()`, `verb_info_hash()`, and `verb_metadata_hash()`.
- New term-manipulation and query builtins in `bf_algorithms.rs`. These provide small, bounded
  building blocks for pattern matching over MOO values and for implementing Datalog/Prolog-like rule
  evaluation in MOO code without writing custom search loops:
  - `term_unify(pattern, value [, bindings [, options]])` unifies supplied MOO values using
    `{'var, name}` variable markers and returns the resulting bindings map or false.
  - `term_match(pattern, values [, bindings [, options]])` applies one pattern to a list of
    candidate values and returns binding maps for successful matches.
  - `term_substitute(template, bindings [, options])` replaces variable markers from a bindings map,
    with options for raising on or leaving unbound variables.
  - `term_query(query, facts [, rules [, bindings [, options]]])` evaluates positive rule/fact
    queries over supplied MOO values, with bounded depth, step, binding, and solution limits.
  - `term_variables(term [, options])`, `term_ground(term [, options])`, and
    `term_normalize(term [, bindings [, options]])` inspect and canonicalize term structures.
- Granular task capability grants via the wizard-only two-argument form of `set_task_perms()`.
  Trusted code can now run as a selected principal while attaching additive, operation-specific
  grants for object reads/writes, object rename/move/recycle/chparent/listing, property
  read/write/define/delete, verb read/write/add/program/call, and selected builtin calls. This lets
  wizard-owned policy code delegate a narrow operation after doing its own authorization check
  instead of temporarily running broad follow-up work as a wizard or changing object ownership.
- New `task_perms()` builtin returning the current permissions principal and active capability
  grants for MOO-level inspection.

`compiler`:

- `include!("path")` and `include_bin!("path")` macros in the objdef compiler for embedding external
  file contents (String and Binary respectively) at compile time.
- List and range comprehensions now support an optional trailing `if` filter clause, for example
  `{ item for item in (items) if valid(item) }`.

`web-host`:

- WebRTC data channel support for realtime event delivery; domain-based routing sends matching
  namespaces over unreliable/unordered data channels, falling back to WebSocket
- Batch world state API: `POST /v1/batch` endpoint for executing multiple world state actions in a
  single transaction (FlatBuffer and JSON payloads)
- Object query API: `GET /v1/objects/query` endpoint for filtered object lookups using parent,
  location, owner, and flag filters with secondary index acceleration
- OpenAPI specification updated for new endpoints

`daemon`:

- New `moor` single-process binary runs daemon, telnet host, and web host in one process.
- `moor` can optionally run an embedded curl worker; is disabled by default.
- Debian packaging now emits a separate `moor` package for the single-process server instead of
  bundling `/usr/bin/moor` into `moor-daemon`.

`rpc`:

- FlatBuffer schema for batch world state RPC and `QueryObjects`
- `QueryObjects` struct with parent/location/owner/flags_all/flags_any filters, wired through
  `WorldState` trait, batch actions, FlatBuffer schema, and daemon message handler
- Remaining batch world state action builder helpers (`ws_request_property`, `ws_request_verb_code`,
  `ws_program_verb`)

`testing`:

- Multi-object benchmark for distributed write workloads
- Integration tests for batch world state RPC

### Changed

`objdef`:

- Add a contextual `clear` clause to property declarations and overrides. It removes the local value
  while allowing permission and metadata updates in the same declaration. Exports now write this
  clause for clear values. Existing files remain accepted, but older importers cannot read the new
  clause. `clear` remains valid as an identifier or constant, including after `=`.

`kernel`:

- New `moor-vm` crate extracted from `moor-kernel`, separating pure VM types (activations, frames,
  opcode loop, unwind, stack ops, exec state) from kernel host services via a `WorldStateCallback`
  trait; kernel provides `KernelHost` impl forwarding to TLS with zero vtable overhead
  (monomorphized generics)
- `value_hash()` now hashes mooR's canonical CBOR representation instead of a literal string form,
  defaults to SHA256, supports additional algorithms (`md5`, `sha1`, `sha224`, `sha256`, `sha384`,
  `sha512`, and `ripemd160`), and can return the raw digest as a binary value.

`daemon`:

- Scheduler rewritten from single-threaded channel-based event loop to direct mutex calls on shared
  `TaskLifecycle` state behind `Arc<Mutex>`, eliminating per-request oneshot allocation and
  unnecessary thread serialization.

`db`:

- Relation-level rebase on CAS failure: if the winning commit didn't modify any relation the loser
  also modified (detected via `Arc::ptr_eq`), re-slot prepared indexes onto the winner's snapshot
  and CAS again without re-checking
- Key-level CAS rebase via bloom filter of modified keys per committed snapshot; enables successful
  rebase when two transactions modify different keys in the same relation
- Cumulative bloom filter on snapshot to skip `check_all` when a committing transaction's keys don't
  overlap any intervening commit's keys; epoch-bounded (resets every 32 versions) to prevent
  saturation
- Tombstone `HashSet`+`RwLock` replaced with lock-free `AtomicBloom` (64KB, <0.02% false positive
  rate at 10K keys), eliminating RwLock contention on the provider read path
- Faster `Instant` on ARM64

`compiler`:

- Compiler rewritten from scratch as a hand-rolled Pratt style parser, much faster than the old Pest
  based grammar.
- Lexical scopes and list/range comprehensions are now always enabled. The corresponding compiler
  options and feature compatibility checks were removed; deprecated daemon and `moorc` feature flags
  are accepted for old configs, but false values warn and are treated as enabled.

`objdef`:

- Report progress while collecting objects for a full objdef export and identify individual objects
  that take longer than five seconds.

`rpc`:

- `InvokeVerb`, `Command`, and `Eval` now carry an `InvocationMode` union instead of a client token.
  `ConnectedInvocation` runs with an interactive connection and sends output to its event stream.
  `InvokeVerb` and `Command` acknowledge submission. `Eval` retains its synchronous `EvalResult`
  reply. `CaptureOutputInvocation` runs with no connection. After the root task finishes, it returns
  one `InvocationResponse` with the outcome and committed narrative output. Successful and failed
  calls preserve this output. Both modes require an `AuthToken`. This principal is the player and
  the authority.
- A captured call waits at most `timeout_ms`, bounded by the new `runtime.max_capture_deadline`
  daemon setting (default 60 seconds, and never more than 300). A `timeout_ms` of zero asks for that
  configured maximum, so a caller need not guess. A request asking for longer is refused rather than
  clamped, and a deadline that passes cancels the task and answers with a `TaskAbortedLimit` time
  error.
- Captured output is bounded. A call that produces more than 10,000 events or 8 MiB of them fails
  rather than accumulating a response nobody can receive. Output the call addresses to another
  player is delivered to that player as usual rather than captured, and a forked task's output is
  published rather than returned.
- `CallSystemVerb` is replaced by `InvokeWelcomeMessage`, which takes no arguments and always
  invokes `#0:do_login_command` as `#0` with its output captured. There is no longer any way to call
  an arbitrary verb with system authority and no credentials.
- HTTP eval uses captured execution. Verb programming now uses only the auth token and creates no
  daemon connection. Webhook system handlers also run without connection state. They retain their
  response type and use the same deadline and cancellation logic.
- The HTTP command, eval, and verb-invocation endpoints accept an optional `timeout_ms` query
  parameter. An absent value or zero uses the daemon maximum. Invalid deadlines return HTTP 400.

### Fixed

- A task whose changes committed now also keeps the messages it sent with `task_send()` and the
  schedules it created or stopped, even if its output could not be delivered. A task that completed
  or suspended used to lose them when the server failed to commit its session output, as did a task
  that suspended during shutdown or was killed by another task just after suspending.
- `toliteral()`, decompiled verb code and objdef exports write printable non-ASCII characters as
  they are, such as `—` or `é`, instead of as `\uXXXX` escapes, so exported source keeps its text.
  Control characters and invisible characters such as zero-width spaces and right-to-left overrides
  are still escaped. String literals also accept `\u{X}` with one to six hex digits.
- Maps with symbol keys iterate in the same order in every server process and after a restart, and
  objdef exports write them in that order. Symbols used to order by when the running server first
  saw each name. The order is otherwise unspecified, and is not alphabetical.
- Decompiled code, exports and `@changes` write a `fn ... endfn` lambda of more than one line as an
  indented block, as it would be written by hand, instead of running its statements together on one
  line.
- A variable declared in a block nested inside a block that declares nothing no longer crashes the
  task. This was easy to hit in a `fn ... endfn` lambda whose body declares nothing at its top
  level, and in the `fn (...) begin ... end endfn` form decompiled lambdas were written in. Verbs
  compiled before this fix keep the fault until they are recompiled.
- `$` inside a list comprehension now means the length of the list being indexed. It read the length
  of the list the comprehension was building, so `{x for x in (l[2..$])}` gave `{}`. Verbs compiled
  before this fix keep the old behaviour until they are recompiled, by programming them again or
  importing them from source.
- The web MCP server's `moo_eval` no longer rewrites multi-statement code: code without a final
  semicolon was wrapped in `return ...;`, so `x = 1; return x + 1` returned 1. Evaluations and world
  tools give the daemon a deadline just under the client's, so a slow task is cancelled and reported
  instead of continuing after the client gave up. `moo_program_verb` reports a compile error with
  its line and column instead of raw JSON, values are no longer printed twice, a world tool whose
  name clashes with a built-in one no longer hides every tool, refreshing world tools notifies the
  client, and a refused login rereads the configuration so an edited password works without a
  restart. Every built-in tool parameter is described.

- Meadow's verb editor shows every kind of compile error with its line, column and problem, for
  example "Duplicate variable in scope: b", and marks the line. Only parse errors were shown; others
  appeared as "[object Object]". The MCP server's `moo_eval` likewise reports a compile error with
  its position instead of only "CompilationError", and command output describes compile errors.

- The web host's HTTP API answers request errors with the status that fits and a JSON body
  `{"code", "error"}` instead of a bare HTTP 500. A missing object, verb or property is 404, a
  permission failure 403, invalid credentials 401, and an unreachable daemon 503; the message names
  what was missing. This covers verb and property listing and retrieval, objects, system properties,
  batch requests, history, presentations and the event log. `POST /v1/eval` with code that does not
  compile returns the compile error, with its position, as `InvocationError(CompilationError)` with
  status 200, and captured commands and verb calls the daemon refuses to start return their error
  the same way. Server errors still use 500, with a generic message.

- Databases created since format 3.0.0 load again when their verbs call `complex_matches`,
  `parse_command`, `load_object`, `reload_object` or `emit_data`. Changing those builtins' declared
  arguments made such verbs fail to load with "Stored program builtin signature mismatch". Verbs
  stored from now on are checked only against the builtins' identities, so a builtin can accept new
  arguments without making existing databases fail to load. Older mooR builds cannot load verbs
  stored by this one.

- Updated TLS certificate verification and bundled roots to reject distrusted emSign intermediates
  whose private keys are publicly known (RUSTSEC-2026-0381, RUSTSEC-2026-0382, and
  RUSTSEC-2026-0383).

- Telnet Djot output preserves ordered-list starting numbers, table alignment and captions, nested
  definitions, and footnote labels. Screen-reader mode suppresses generated ANSI styling and MOO
  highlighting. Highlighted MOO code preserves Unicode text and blank lines.

- Resumed tasks preserve delivered values and errors across transaction retries. This prevents
  `read()` input and worker responses from reverting to their pre-wait placeholders.

- Calls after `set_verb_code()` use the updated program, including later calls in the same task.
  Active calls finish their original program. Program lookups also refresh after transaction
  changes.

- Meadow keeps showing new output after confirming an exit or command from the transcript.
  Successful submission no longer restores focus to an old link and pins the transcript there.

- History requests after an event ID no longer repeat that event when the UUID ends in `ff`.

- Assigning an object's `.owner` preserves ownership of its inherited `c` properties, as in
  LambdaMOO. Previously, untouched properties changed owner while locally written properties kept
  their owner. Use `set_property_info()` or a core ownership helper to transfer properties
  explicitly.

- Meadow no longer adds blank lines between HTML blocks in room descriptions and other narrative
  output. Plain text and code retain their spacing.
- Snore change reviews display and count new upstream verbs without failing to render the review
  page.
- Cowbell change reviews avoid duplicate whole-core comparisons during fetch and apply. Comparisons
  skip property values outside the update, and apply formats receipts only for applied changes.
  Repeating `@changes fetch` now links to the existing review or its status.
- Cowbell's bare `@changes` command opens its overview instead of reporting "Invalid argument". Help
  links for commands without argument placeholders now use the complete command directly.
- Change reviews account for inherited permissions when comparing value-only property overrides,
  avoiding false local edits after import.
- Meadow can refresh a stale change comparison against the running MOO. Refreshing asks for
  confirmation before clearing saved choices and unsaved edits.

- Tasks now report an error if they cannot load `$handle_uncaught_error`. Previously, these tasks
  could leave callers waiting indefinitely for a result.

`telnet-host`:

- Deliver inbound client-data message names as strings to prevent client-supplied GMCP and MSDP
  names from accumulating permanently in the symbol table.
- Honor client-initiated CHARSET requests and disable both negotiated directions when a connection
  option is turned off.
- Limit retained GMCP support declarations to 1,024 packages per connection and reject MXP command
  links containing decoded control characters or renderer delimiters.
- Use the daemon's JSON boolean mode from the first GMCP message, including connections accepted
  during host startup. MSSP now reports the actual connected-player count.

`kernel`:

- Match exception handlers by error code even when an error carries a value. Typed `except` clauses
  and error-catching expressions now catch these errors and retain their payloads.
- objdef dumps now include the calling task's pending changes. Reload and constants parsing use the
  configured language features. In-memory source labels no longer permit filesystem includes.
- A load or reload failure after writes begin now aborts the task and rolls back its transaction,
  including earlier writes. Catching an error cannot commit a partial import. Administrative imports
  retry commit conflicts and report success only after commit.

- Defer input, worker responses, explicit task resumes, and maintenance wakeups during GC sweep.
  Resumed tasks keep their return values or errors. Shutdown cancels these accepted responses
  instead of starting more execution or saving incomplete continuations.

- Keep expired task continuations visible to garbage collection and shutdown until dispatch. Timer
  and immediate wakeups now wait during GC sweep and stop dispatching during shutdown.
- Ignore queued wake signals from an earlier suspension of the same task. These signals could
  otherwise resume a task before its current wake condition was satisfied.

- Resume tasks queued during garbage collection when the collection finishes. Previously, new GC
  waiters could remain suspended until a server restart.
- Release GC admission and waiting tasks after a GC worker panic, so later collection cycles can
  run.
- Report task resumption and retry setup failures to callers, release dependent tasks, and settle
  scheduled firings. Retry setup errors no longer panic in the scheduler service.
- Ignore completion, retry, and panic callbacks from replaced task attempts. Late callbacks no
  longer remove a replacement task or publish its pending effects.
- Reject message and transaction-renewal requests from replaced task dispatches. Late requests no
  longer drain the replacement's mailbox or change its pending effects.
- Keep pending schedule changes with their originating task dispatch. Late create, stop, and query
  requests no longer change or expose a replacement task's unpublished schedules.
- Ignore stale session, fork, and task-control requests from replaced task dispatches. A late
  notification error or player-switch reply no longer changes the replacement task's identity or
  cancellation state.
- Retain terminal task results during session finalization, including cancellation and transaction
  renewal failure. Concurrent abort requests wait for the reserved result.
- Preserve empty enclosing scopes when calling nested parameterless lambdas, preventing a panic when
  their bodies access local bindings ([#554](https://github.com/timbran-project/moor/issues/554)).
  Stored program format 6 retains the entry layout; affected older programs need recompilation.
- Preserve JSON `null` values as `$nothing` (`#-1`) across `parse_json()` and `generate_json()`
- Handle failures while renewing a task transaction after commit without retrying or
  double-committing tasks in `suspend(0)`, immediate `task_recv()`, `commit()`, and fork dispatch
- Advance task ID allocation past restored suspended tasks so newly submitted tasks cannot reuse
  persisted IDs after restart
- Permission compatibility fixes for regular programmer/user operations:
  - Built-in object attribute assignment for `.name`, `.r`, `.w`, and `.f`, `move()`, `chparent()`,
    and `recycle()` now require owner-or-wizard authority instead of accepting public object write
    alone.
  - `add_verb()` no longer requires the caller to have the programmer bit when the caller otherwise
    has object write permission and owner authority.
  - `verb_code()` no longer requires the caller to have the programmer bit when the caller has read
    permission on the verb.
  - `delete_verb()` is authorized by write permission on the object defining the verb, not ownership
    of or write permission on the verb itself.
  - `object_bytes()` and `connection_name()` now check current task permissions rather than
    `caller_perms()`.
- `parse_command()` result map: `argstr` key/value types were swapped (key used `v_str`, value used
  `use_sym_or_str`) and `prep` key used `v_str` instead of `use_sym_or_str`.
- `kill_task(task_id())` now aborts the current task instead of completing successfully.
- `add_verb()` and `set_verb_info()` now reject empty and all-space verb names, matching LambdaMOO.
- Stale timer wheel entries no longer cause spurious task wakes; added monotonic generation counter
  to `TimerEntry` and `SuspendedTask` so that re-suspended tasks discard leftover timer entries from
  previous suspensions

`db`:

- `delete_property()` is authorized by write permission on the object defining the property, not
  ownership of or write permission on the property itself.
- `queue_info()` is now available to regular callers instead of requiring wizard permissions.

`daemon`:

- Daemon and host YAML configuration loading now uses direct serde/clap overlay logic instead of
  Figment, rejects unknown keys instead of silently ignoring stale or misspelled keys, and preserves
  the current config-file shapes. Book examples now use the current `features`, `import_export`, and
  `database` section names.

`docs`:

- Corrected book documentation for `verb_info()`, `verb_code()`, `set_verb_code()`, `add_verb()`,
  `delete_verb()`, and `queue_info()` permission and error behavior.

`compiler`:

- Duplicate constants (both duplicate names and duplicate values) now detected and rejected in
  objdef compiler
- Large objdef imports no longer stall while calculating verb source locations by repeatedly
  scanning each object file from the beginning
- Adjacent closing delimiters on nested flyweights no longer parse as right-shift operators
- Objdef imports and checkpoint exports reject empty verb names with actionable diagnostics
- Trailing newlines in objdef output corrected
- Fixed duplicate declarations in compiler roundtrip proptests

`infra`:

- SDK publish job fixed (missing build step, incorrect relative dirs)

`telnet-host`:

- Rich formatted telnet output (`text/djot` and `text/markdown`) now normalizes line endings to
  `CRLF` before sending to clients, avoiding layout issues in less-tolerant telnet clients

## [1.0.1] - 2026-06-14 (`v1.0-release` branch)

### Fixed

`kernel`:

- Permission compatibility fixes for regular programmer/user operations:
  - Built-in object attribute assignment for `.name`, `.r`, `.w`, and `.f`, `move()`, `chparent()`,
    and `recycle()` now require owner-or-wizard authority instead of accepting public object write
    alone.
  - `add_verb()` no longer requires the caller to have the programmer bit when the caller otherwise
    has object write permission and owner authority.
  - `verb_code()` no longer requires the caller to have the programmer bit when the caller has read
    permission on the verb.
  - `delete_verb()` is authorized by write permission on the object defining the verb, not ownership
    of or write permission on the verb itself.
  - `object_bytes()` and `connection_name()` now check current task permissions rather than
    `caller_perms()`.

`db`:

- `delete_property()` is authorized by write permission on the object defining the property, not
  ownership of or write permission on the property itself.
- `queue_info()` is now available to regular callers instead of requiring wizard permissions.

`docs`:

- Corrected book documentation for `verb_info()`, `verb_code()`, `set_verb_code()`, `add_verb()`,
  `delete_verb()`, and `queue_info()` permission and error behavior.

## [1.0.0-rc2] - Forthcoming (`v1.0-release` branch)

### Fixed

`kernel`:

- `parse_command()` result map: `argstr` key/value types were swapped and `prep` key used wrong
  string type
- `parse_command()` behaviour for matching "here" was broken for dobj/iobj matching. Now defaults to
  player location with an optional new argument to override.

## [1.0.0-rc1] - 2026-03-05 (`v1.0-release` branch)

### BREAKING: Database Migration Required

**This release breaks binary database compatibility** for the world DB, tasks DB, and connections
DB. This is due to the upgrade to fjall 3.0, and we took this opportunity to also improve opcode
encoding and the task/connection DB formats. This is intended to be the final breaking change before
the 1.0 stable release.

**Migration steps:**

1. Export your world to objdef format using `dump_database()` or the objdef dump tools
2. Shut down the server
3. Delete your entire binary database directory
4. Restart the server and re-import from your objdef dump

Databases from beta7 and earlier cannot be loaded directly.

### Added

`kernel`:

- New `task_send()` and `task_recv()` builtins for inter-task messaging; allows wizard or task owner
  to send transient messages to a task, with `task_recv()` supporting both blocking and non-blocking
  modes. Delivery is deferred until the sending task commits; reception is a transaction boundary
  similar to `read()`
- New `server_options.max_task_mailbox` to configure a cap on task mailbox size
- New `hotp()`, `totp()`, `random_bytes()`, `encode_base32()`, and `decode_base32()` builtins for
  two-factor authentication support (TOTP defaults to SHA256; use `'sha1` for Google Authenticator
  compatibility)
- `round()` now accepts optional second argument to specify decimal places
- `renumber()` now supports bidirectional conversion between numeric and UUID object IDs
- Flyweight slots can now be assigned in-place like maps and lists (e.g., `myfw.slot = value;`)
  without using `flyslotset()`. This is a copy-on-write operation.
- New `emit_data()` builtin for structured client state synchronization over the websocket
- New `flycontentsset()` builtin
- New `complex_matches()` builtin to return all matches from the best match tier
- `complex_matches()` now supports `"all "` and `"*."` prefixes to return matches from all tiers
  (exact, prefix, substring, fuzzy) in priority order instead of just the best tier

`daemon`:

- Support for both IPC and TCP ZeroMQ binding on same daemon
- New OAuth2 non-cookie flow support

`db`:

- Propagate more information on transaction conflict causes to logs
- Write optimization - handle all writes in one thread and batch together; when queue backs up,
  coalesce writes for the same tuple.
- Smart merging / optimistic concurrency improvements ("CRDT-lite"):
  - New "smart merging" for `List`, `Map`, `String`, and `Flyweight` types using operation hints to
    resolve conflicts automatically when changes are commutative (e.g., concurrent appends or unique
    key inserts)
  - Extensible `ConflictResolver` trait allowing for custom conflict resolution strategies
  - Support for idempotent writes (accepting identical values on conflict)
  - Improved trait bounds for database relations (`RelationDomain` and `RelationCodomain`)
  - Enhanced concurrency testing with expanded `shuttle` proptests

`testing`:

- Basic benchmarking "core" and simple bench tool for now just some example tick loops in an RPG
  style

`tools/moorc`:

- `--test-files` (alias `--test-directory`) supports recursive directories and glob patterns for
  moot tests

`web-sdk`:

- New published `web-sdk` package, extracted from the former in-repo web client to support Meadow
  and other web consumers
- New reusable mock web-host transport test harnesses for client testing
- Web-host version of MCP tool
- Centralized E2E decryption and DTO mapping

`docs`:

- New Flyweights chapter in the book
- OpenAPI 3.1.0 spec added and served at `/openapi.yaml`
- OpenAPI-derived WebSocket documentation added to the book

### Changed

`kernel`:

- Fork dispatch now commits and requests a fresh transaction before scheduling new tasks
- `queued_tasks()` prefers the top non-builtin activation for prepared tasks
- `parse_command()` now accepts optional 4th argument to specify fuzzy match threshold
- Stored program format bumped to version 3 to enforce hard incompatibility with chained assignments
  through builtin properties
- Scheduler immediate-wake handling has been optimized to reduce dispatch overhead
- Verb flag and permission metadata is now cached along execution flow to reduce repeated lookups
- `complex_match()` now defaults to no fuzzy matching (threshold `0.0`)
- `complex_match` ordinals count across match tiers and `N.subject` tokens are supported
- `pcre_match()` now uses boolean args for `case_matters` and `repeat_until_no_matches`

`daemon`:

- Improved server/client heartbeat for better detection of lost connections
- Add SIGUSR1 handler for graceful shutdown which also exports an objdef dump
- Trigger said SIGUSR1 when low-level (fjall) DB write failures occur
- API routes versioned under `/v1` prefix (replacing `/api/*`)

`web-host`:

- API surface was reorganized with stricter request/content negotiation handling
- OAuth2 flow was hardened and expanded for deployment support
- Explicit OpenAPI specification published

`telnet-host`:

- Default content output changed to plain ASCII
- Support for screenreader no-ansi-grafx mode

`db`:

- Shutdown on DB write failures instead of continuing in an inconsistent state
- Commit processing internals moved from channel-centric flow to lock-based coordination
- Write locking now uses `parking_lot::Mutex` for lower synchronization overhead
- Reduced transaction snapshot pointer churn and decoupled read-only cache publication
- Removed cache mutexes and centralized transaction-local mutability for cache paths
- `moor-db` internals were split/flattened to simplify module boundaries and public API usage

`deployment`:

- Added easier start scripts for running mooR locally.

`cores`:

- Default tick limit for `lambda-core` increased

`web-client`:

- The web client has been removed from this repository and renamed to
  [`meadow`](https://codeberg.org/timbran/meadow), now maintained as its own Git repository
- Shared TypeScript transport/client pieces were split into the published `web-sdk` package used by
  Meadow

`web-sdk`:

- Initial attach now skips reattach to preserve "connected" semantics
- WebSocket session/control-frame handling was centralized in `web-sdk` and shared by clients

`mcp-host`:

- JSON-RPC handling has been hardened for stricter 2.0 semantics, including batch request handling
  and proper notification behavior

`infra`:

- FlatBuffer schema now published to npm registry
- Switched to a maintained `rust-zeromq` fork

### Fixed

`kernel`:

- Allow task owners (not just wizards) to kill their suspended tasks
- `suspend()` no longer hangs indefinitely for very short (sub-millisecond) delays
- Set default return value for `suspend()` calls that might retry
- Property definition now correctly fails if a child already has a property with the same name
- `queued_tasks()` and `active_tasks()` now filter by `task_perms` correctly
- Fixed potential data race in `valid_task()`
- Reset task clock on commit failures
- Added missing `E_PERM` mapping for `!r` verbs
- Return `false`/`0` for unprogrammed verbs for LambdaMOO compatibility (#621)
- Use proper exponential backoff for transaction abort-retry
- Chained assignments through builtin properties (e.g., `this.location.inventory = xxx`) no longer
  cause E_PERM errors; fixed excessive redundant writes (#625)
- Variables beginning with `global` (e.g., `global_salt`) now compile correctly
- `range_set()` on strings now returns `E_RANGE` when the start index is out of bounds (#627)
- `complex_match()` now returns `E_INVARG` when keys and targets lengths differ
- `pcre_match()` now handles unmatched optional capture groups without panicking
- Fixed replacement behavior in `pcre_replace()` and avoided cascading failures after regex errors

`compiler`:

- Decompilation for optional lambda arguments now handled correctly
- Fixed decompilation for various set operations including `PutPropAt`
- Fixed decompiler output for computed verb names adding extra parentheses (#626)

`db`:

- Cleaned up transaction conflict UUID holder output in logs
- Fixed subtle race condition on verb/prop/ancest cache
- Ownership transfer semantics now match LambdaMOO/ToastStunt: only wizards may reassign object,
  property, or verb ownership

`daemon`:

- Connection handling improvements for soft/hard detach behavior; ping timeout fixes
- IPC worker processes no longer assume CURVE encryption is required
- Reduced log spam for dangling connections, `bf_respond_to`, remote verb invocations, and
  connection handling
- `bg_seconds()` and `fg_seconds()` now accept float arguments
- Event-log history no longer replays or re-records presentation events

`var`:

- `range_set()` on strings now handles UTF-8 offsetting correctly (#627)

`mcp-host`:

- Added ping/pong support for proper connection liveness checking
- Fixed resolve_object bugs
- Fixed connection management

`telnet-host`:

- UTF-8 multibyte character input sequences now handled correctly
- Handle multibyte IAC telnet sequences, passing them to `$do_out_of_band_command` as Binary
  payloads

`web-host`:

- Unify auth extraction and RPC client usage with typed Axum extractors
- Fixed initial websocket attach to skip reattach and preserve "connected" semantics
- Improved reconnect diagnostics

`web-sdk`:

- Fixed event ID attribution for historical event logging to prevent event duplication on refresh
- Fixed web MCP runners
- Patched places where `None` values were leaking through (e.g., `clear_property` now raises
  `E_INVARG` for properties with no parent)
- Allow multiple MOOs for web-mcp client
- Restored missing `ws-session` module after refactor

`infra`:

- Fixed missing license headers in several source files

`rpc`:

- Added deserialization coverage for `WorldStateError` and `CompileError` RPC error payloads

## [1.0.0-beta7] - 2026-01-01

### Added

`mcp-host`:

- MCP diff/patch tools for object and verb definitions
- Additional MCP command/eval tools, including agent compile-test support

`db`:

- Track commit and conflict counts in `db_counters`

`compiler`:

- Proptest-based AST roundtrip tests with expanded statement generators

`docs`:

- Web-client section added to the book with expanded guidance
- Document new boolean, task, and list builtins

`kernel`:

- New `all`, `none`, `tobool`, and `valid_task` builtins for truthiness checks and task validation

### Changed

`compiler`:

- Rename type constants to `TYPE_*` format Requires code migration.
- Allow `begin`/`end` as identifiers for compatibility

`core`:

- Disable `$recycler` by default in the LambdaMOO core fork

`kernel`:

- `slice()` now mirrors ToastStunt-style indexing with default index 1 and list/string handling
- `parse_json()` boolean conversions now honor boolean-return configuration
- `toint()` now converts booleans to 1 or 0, and boolean-returning builtins are consistent when
  enabled

`tooling`:

- Textdump import now more fully supports ToastStunt format
- Remove legacy textdump export support

### Fixed

`compiler`:

- Treat NBSP as whitespace in program input streams
- Prevent panic on freefloating `$` expressions
- Order parser keywords by length to avoid prefix matching errors
- Fix capture analysis for same-named lambda variables
- Fix transitive capture and chained lambda call handling

`kernel`:

- Correct line number offsets reported for `for`-range errors
- Align `bf_isa` behavior with the ToastStunt equivalent

## [1.0.0-beta6] - 2025-12-28

### Added

`daemon`:

- New `event_log` builtin for explicitly logging to player event history without immediate output
- New `urlencode` and `urldecode` builtins for URL encoding/decoding
- ASCII art banner at launch

`web-client`:

- **Rewritable prompt events** - send placeholder messages that can be replaced later (useful for
  background processing or multi-step workflows)
- **Inline command links** - MOO output can now include clickable links and inspection operations
- **Collapsible look headings** - look output sections can be collapsed
- **Player creation wizard** - improved new player flow with an (optional) privacy policy stage and
  pronouns selection and thumbnail/avatar pic upload
- Add ability to force reload/import from objdef files in object browser
- Application-level WebSocket keep-alive messages to prevent proxy timeouts
- Object browser verb editor can now edit verb names and argument specs

### Changed

`daemon`:

- Connections and tasks databases now compact every 5 minutes to prevent journal bloat
- Stale connections pruned from connections DB at startup and periodically
- Connection timestamp updates batched and compaction runs asynchronously

`db`:

- Exponential backoff added to transaction start spin-loop to reduce CPU waste under contention
  (#586)

`web-client`:

- Improved colour system for both dark and light themes
- Code editors now use comic-mono font
- General object browser look & feel improvements
- Command history preserves edits when navigating with arrow keys
- Auto-say mode disabled by default

### Fixed

`compiler`:

- Arrow lambda parameter scopes now properly isolated (fixes DuplicateVariable errors when multiple
  arrow lambdas use the same parameter name)
- Assignment into captured variables in lambdas now forbidden to reduce confusion
- Multi-statement lambdas now handled correctly in decompile and unparse (#583)
- Transitive capture for nested lambdas (outer lambdas now correctly capture variables needed by
  inner lambdas)

`daemon`:

- Textdump writer crash on UUID objects (#584)

`tooling`:

- Objdef dump bug where flyweight delegates were not being substituted with symbolic constants
- Import/export ID names now validated and de-duplicated on dump

`web-client`:

- Light theme popup styling
- Object browser verb editor: fixed 'd' flag not rendering/editing properly
- Object browser verb editor: fixed multi-aliased verb names getting lost when editing

## [1.0.0-beta5] - 2025-12-20

### Added

`daemon`:

- New floating-point math builtins
- New `html_query` builtin for fuzzy HTML parsing
- `listen()` now accepts ToastStunt-style options maps
- `bf_eval` can accept predefined variable bindings

`telnet-host`:

- TLS support for inbound telnet connections
- TCP keep-alive configuration options

`web-client`:

- Verb suggestions palette with optional auto-say mode
- Link previews and an iframe-based welcome screen

`mcp-host`:

- Support for requesting external core MCP tools from a running MOO

### Changed

`web-host`:

- WebSocket auth now uses a subprotocol to pass tokens and client metadata

`telnet-host`:

- Djot formatting replaces markdown rendering

`curl-worker`:

- TLS stack now uses rustls, removing the implicit OpenSSL dependency

### Fixed

`daemon`:

- UTF-8 correctness in `match`/`rmatch` and string search/replace
- Password prompt flow and login command handling
- `parse_command` environment setup errors
- New task scheduling now runs immediately again

`telnet-host`:

- Listener port mismatch in argument handling

`web-client`:

- Mobile sizing regressions

## [1.0.0-beta4] - 2025-12-10

### Added

`web-client`:

- **Generic text editor component** - presentable editor for editing descriptions, mail, notes, etc.
- **Speech bubbles** for `say` events (optional, disabled by default) for cores that tag their
  events right
- **Upload prompt** for image uploads (thumbnails, etc.) allows uploading of images to cores that
  support it.

testing:

- LambdaMOO compatibility test harness for comparative testing against the reference implementation

### Changed

`daemon`:

- **Major performance improvements** to the core `Var` type and VM execution:
  - Restructured core value type from Rust enum to tagged union for faster cloning
  - Optimized type dispatch logic throughout the VM
  - Switched string storage to use `arcstr` for more efficient string handling
  - Refactored VM environment and activation construction for reduced overhead
  - Reduced copies in FlatBuffers serialization for RPC layer
- Sequence updates moved off the main thread for improved concurrency

### Fixed

`daemon`:

- **CRITICAL**: Fixed garbage collection bug where anonymous objects located inside other objects
  were incorrectly collected (objects whose only reference was their container were being lost)
- Fixed lambda capture analysis to correctly handle nested scopes (was incorrectly capturing
  variables from nested lambdas and inner scopes)

packaging / release:

- Fixed deb package signing in workflow and instructions

---

## [1.0.0-beta3] - 2025-12-03

### Added

`mcp-host`:

- **New Model Context Protocol (MCP) server** - enables AI assistants like Claude to interact with
  MOO worlds
  - Connect as wizard or player with configurable permissions
  - Automatic reconnection support for long-running sessions
  - Rich prompts and function help for AI interaction
  - Object definition dump/diff capabilities
  - Included in Docker images
  - Debian package support for distribution through Debian repository

`daemon`:

- New "yes to all" form option for prompts
- Script for verifying that builtin table changes are stable

packaging / release:

- GPG signing support for all Debian packages built by cargo-deb and dpkg-deb
  - Workflow now imports GPG key from secrets and signs packages automatically
  - Users can verify package authenticity with `dpkg-sig --verify`

### Changed

`daemon`:

- `ftime()` builtin now accepts boolean argument (not just int) for better type safety

`web-client`:

- Continued TTS (text-to-speech) improvements
- Better display and reading of 'inset' content panels

`db`:

- Performance optimization: skip conflict checking when no concurrent commits occur
- Relations now marked as fully loaded at initial import, which then skips later loads, meaning perf
  improvements in transaction/database layer that should help avoid gratuitous disk seeks.

### Fixed

`daemon`:

- **CRITICAL**: Fixed garbage collection bug with anonymous objects that could cause accidental
  premature collection of objects that still had references
- Fixed `parse_json` to handle null JSON values like ToastStunt for compatibility
- Fixed `none` values incorrectly appearing in error stack frames in exception handling
- Fixed regression in `ftime()` caused by off-by-1 error in argument handling

`telnet-host`:

- Better handling of linefeeds from markdown/djot formatted content

`web-client`:

- Improved display of inset content panels
- General accessibility / TTS improvements

packaging / release:

- Fixed Docker build failures caused by missing `moor-mcp-host` binary in release builds
- Fixed deployment directory permissions for Docker setups
- Removed unused .env files from deploy directories

testing:

- Added script to verify builtin table stability

---

## [1.0.0-beta2] - 2025-11-26

### Added

- Book documentation for `parse_command` and related builtins
- Object browser can be opened focused on a specific object from MOO code
- Web client eval panel has proper return value MOO literal output

### Changed

- Upgraded ariadne library for compiler error reporting
- Anonymous objects can now be transmitted over RPC to hosts (but not for use as a stored reference,
  e.g. not traced for GC)
- Dependency updates (Cargo, npm)

### Fixed

`daemon`:

- Critical bug fix: property and verb cache keys now work correctly with UUID objids and anonymous
  objects (#575)
- `handle_task_timeout` and `handle_uncaught_error` verbs now called correctly
- Fixes to line numbers & file names in objdef compilation errors. They were showing inconsistently.

`web-client`:

- Web client reconnection (hopefully) no longer spams connection attempts (#567)
- Web client disconnection events now fire correctly
- Web-client object browser pre-selection fixes
- Web client remembers user's encryption prompt choice

packaging / release:

- IPC socket directories for Debian package installs

### Known Issues

`web-client`:

- TTS dictation inside "inset" panels constantly repeats itself as new events are added to them.
- Odd formatting of spacing inside the fixed-width "ANSI graphics" eval error output

---

## [1.0.0-beta1] - 2025-11-18

### Status

**This marks the beginning of the 1.0-beta phase.** The core runtime and database formats are now
considered stable. mooR is in feature freeze, with focus on bug fixes, documentation, and
performance optimization leading up to the 1.0 stable release.

### Added

- Official pre-built Docker images available on Codeberg Container Registry
  - `codeberg.org/timbran/moor:latest-x86_64` and `latest-aarch64` for backend services
  - `codeberg.org/timbran/moor-frontend:latest-x86_64` and `latest-aarch64` for frontend
- Debian packages published to Codeberg Debian package repository
- Production deployment configurations in `deploy/` directory:
  - `telnet-only/` - Minimal telnet-only setup
  - `web-basic/` - Web-enabled HTTP deployment
  - `web-ssl/` - Production HTTPS with Let's Encrypt
- Comprehensive deployment documentation in README files
- Formal ChangeLog documenting release history and stability commitments

### Changed

- **Database format is now stable**: Database format version `release-1.0.0` is locked for the beta
  period
  - Pre-beta version 3.0.0 databases are automatically migrated to `release-1.0.0` on first startup
  - Migration is a simple version marker update (no data format changes)
  - No breaking format changes expected before stable 1.0 release
  - LambdaMOO 1.8.x textdump databases continue to be fully supported
- Simplified database migration: Older pre-beta formats (1.0.0, 2.0.0) no longer supported for
  direct migration
- Docker Compose examples now default to pre-built images from Codeberg
- Development docker-compose.yml includes improved documentation for importing traditional textdump
  databases
- README updated to reflect beta status and feature freeze

### Fixed

- GPL-3.0 license metadata in Debian packages
- Docker build resource management for multi-architecture builds

### Known Issues

- None documented yet - this is the baseline for the 1.0-beta phase
