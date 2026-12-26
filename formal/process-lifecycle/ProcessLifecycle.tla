---- MODULE ProcessLifecycle ----
(***************************************************************************)
(* Formal model of harness-switch child-process ownership, signal          *)
(* forwarding, watcher stand-in, caller SIGKILL, SIGCHLD=SIG_IGN, and      *)
(* kernel PID reuse.                                                       *)
(*                                                                         *)
(* Maps 1:1 to crates/harness-switch/src/{proc,observe,supervise,          *)
(* codex/drain,launch,refresh,claude/check_week,app}.rs.                   *)
(***************************************************************************)
EXTENDS TLC, Naturals

CONSTANTS
    Mode,                    \* "observed" | "switched" | "check" | "foreground"
    DeathBinding,            \* "none" | "pdeathsig" | "watcher"
    SignalKind,              \* "raw_pid" | "locked_pid" | "pidfd" | "win_handle"
    InstallSigchldHandler,   \* BOOLEAN: install SIGCHLD handler before spawn
    AllowCallerSigchldIgn,   \* BOOLEAN: caller may start wrapper with SIGCHLD=SIG_IGN
    ReapBeforeRelease,       \* BOOLEAN: TRUE reproduces #96 (reap before watcher/target release)
    ClearTargetBeforeReap,   \* BOOLEAN: FALSE reproduces #105 (reap without clearing target)
    FollowBeforeStdoutEof,   \* BOOLEAN: FALSE reproduces #106 (watcher waits for stdout EOF)
    AllowGrandchild,         \* BOOLEAN: CLI may spawn grandchild holding stdout open
    AllowWaitFail,           \* BOOLEAN: waitid / kevent may fail (e.g. EMFILE)
    AllowPidfdFail,          \* BOOLEAN: pidfd_open may fail (ENOSYS/EMFILE) and fall back
    WaitFailReapsBeforeClear,\* BOOLEAN: TRUE models main's wait_unreaped fallback reaping early
    FollowCanGiveUpEarly,    \* BOOLEAN: TRUE models macOS follow thread 3s kevent timeout
    SingleOwnerTerminate,    \* BOOLEAN: TRUE = single-owner terminate; FALSE = try_wait then kill
    AllowSwitch,             \* BOOLEAN: allow one account switch in "switched" mode
    StopNewsCanReap          \* BOOLEAN: TRUE = the wait that takes a stop also takes, and reaps, an exit

VARIABLES
    wrapper,                 \* "init" | "opening_pidfd" | "running" | "stopping_trywait"
                             \* | "wait_unreaped" | "taking_stop" | "releasing" | "clearing"
                             \* | "reaping" | "post_reap" | "exited" | "dead"
    cli,                     \* "none" | "pre_exec" | "alive" | "zombie" | "reaped"
    pidOwner,                \* "free" | "cli" | "foreign"
    cliPdeathsig,            \* BOOLEAN: Linux kernel PR_SET_PDEATHSIG(SIGKILL) armed on cli
    sigchldIgnored,          \* BOOLEAN: kernel SIGCHLD=SIG_IGN active for wrapper
    grandchildHoldsStdout,   \* BOOLEAN: grandchild still holds CLI stdout pipe open
    watcher,                 \* "none" | "wait_pid" | "armed" | "done"
    wrapperPipeOpen,         \* BOOLEAN: wrapper holds write end of watcher pipe
    cliPipeOpen,             \* BOOLEAN: pre-exec shim holds write end of watcher pipe
    watcherPipeMsg,          \* "empty" | "pid" | "pid_ended" | "ended"
    followPc,                \* "none" | "watching" | "done" | "dead"
    targetSet,               \* BOOLEAN: signal-forwarder target currently armed
    pidfdTarget,             \* "none" | "cli" | "foreign" | "disarmed" | "fallback_locked"
    fwdPc,                   \* "none" | "idle" | "loaded" | "dead"
    fwdLoadedKind,           \* "none" | "raw" | "cli" | "foreign"
    pendingTermSig,          \* BOOLEAN: caller termination signal queued for forwarder
    switchesLeft,            \* 0..1: remaining account switches in "switched" mode
    stoppingForSwitch,       \* BOOLEAN: current terminate is for an account switch
    foreignSignalled,        \* BOOLEAN: any actor signalled a foreign process
    foreignSignalBy,         \* "none" | "wrapper_terminate" | "forwarder" | "watcher" | "witness"
    witness,                 \* "none" | "met" | "idle" | "looking" | "done"
    witnessTarget            \* "none" | "cli" | "foreign" | "disarmed"

witnessVars == <<witness, witnessTarget>>

lifecycleVars == <<
    wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
    grandchildHoldsStdout, watcher, wrapperPipeOpen, cliPipeOpen,
    watcherPipeMsg, followPc, targetSet, pidfdTarget, fwdPc,
    fwdLoadedKind, pendingTermSig, switchesLeft, stoppingForSwitch,
    foreignSignalled, foreignSignalBy
>>

vars == <<lifecycleVars, witnessVars>>

HasForwarder ==
    Mode \in {"observed", "switched", "foreground"} /\ SignalKind /= "win_handle"

\* `proc::run_in_foreground` on Linux: a second process of this program signals the CLI too.
HasWitness ==
    Mode = "foreground" /\ DeathBinding = "pdeathsig" /\ SignalKind = "pidfd"

WitnessLetGo ==
    witness \in {"none", "done"}

AutoReapOnExit ==
    sigchldIgnored \/ wrapper = "dead"

\* Kernel delivers a signal to a raw numeric PID.
SignalRawPid(actor) ==
    IF pidOwner = "foreign" THEN
        /\ foreignSignalled' = TRUE
        /\ foreignSignalBy' = actor
        /\ UNCHANGED <<cli, pidOwner, cliPipeOpen>>
    ELSE IF pidOwner = "cli" /\ cli \in {"pre_exec", "alive"} THEN
        /\ IF AutoReapOnExit THEN
               /\ cli' = "reaped"
               /\ pidOwner' = "free"
           ELSE
               /\ cli' = "zombie"
               /\ UNCHANGED pidOwner
        /\ cliPipeOpen' = FALSE
        /\ UNCHANGED <<foreignSignalled, foreignSignalBy>>
    ELSE
        UNCHANGED <<cli, pidOwner, cliPipeOpen, foreignSignalled, foreignSignalBy>>

\* Kernel delivers a signal via Linux pidfd bound to `kind` ("cli" or "foreign").
SignalPidfdKind(kind, actor) ==
    IF kind = "foreign" THEN
        /\ foreignSignalled' = TRUE
        /\ foreignSignalBy' = actor
        /\ UNCHANGED <<cli, pidOwner, cliPipeOpen>>
    ELSE IF kind = "cli" /\ cli \in {"pre_exec", "alive"} THEN
        /\ IF AutoReapOnExit THEN
               /\ cli' = "reaped"
               /\ pidOwner' = "free"
           ELSE
               /\ cli' = "zombie"
               /\ UNCHANGED pidOwner
        /\ cliPipeOpen' = FALSE
        /\ UNCHANGED <<foreignSignalled, foreignSignalBy>>
    ELSE
        UNCHANGED <<cli, pidOwner, cliPipeOpen, foreignSignalled, foreignSignalBy>>

SignalWinHandle ==
    /\ IF cli \in {"pre_exec", "alive"} THEN
           /\ cli' = "reaped"
           /\ pidOwner' = "free"
       ELSE
           UNCHANGED <<cli, pidOwner>>
    /\ cliPipeOpen' = FALSE
    /\ UNCHANGED <<foreignSignalled, foreignSignalBy>>

AppendEnded(msg) ==
    CASE msg = "empty" -> "ended"
      [] msg = "pid"   -> "pid_ended"
      [] OTHER         -> msg

Init ==
    /\ wrapper = "init"
    /\ cli = "none"
    /\ pidOwner = "free"
    /\ cliPdeathsig = FALSE
    /\ sigchldIgnored \in IF AllowCallerSigchldIgn THEN {FALSE, TRUE} ELSE {FALSE}
    /\ grandchildHoldsStdout = FALSE
    /\ watcher = "none"
    /\ wrapperPipeOpen = FALSE
    /\ cliPipeOpen = FALSE
    /\ watcherPipeMsg = "empty"
    /\ followPc = "none"
    /\ targetSet = FALSE
    /\ pidfdTarget = "none"
    /\ fwdPc = "none"
    /\ fwdLoadedKind = "none"
    /\ pendingTermSig = FALSE
    /\ switchesLeft = IF Mode = "switched" /\ AllowSwitch THEN 1 ELSE 0
    /\ stoppingForSwitch = FALSE
    /\ foreignSignalled = FALSE
    /\ foreignSignalBy = "none"
    /\ witness = "none"
    /\ witnessTarget = "none"

(***************************************************************************)
(* 1. Wrapper startup, CLI spawn, and Linux pidfd_open                     *)
(***************************************************************************)

WrapperSpawn ==
    /\ wrapper = "init"
    /\ wrapper' = IF SignalKind = "pidfd" THEN "opening_pidfd" ELSE "running"
    /\ sigchldIgnored' = IF InstallSigchldHandler THEN FALSE ELSE sigchldIgnored
    /\ cli' = IF DeathBinding \in {"pdeathsig", "watcher"} THEN "pre_exec" ELSE "alive"
    /\ pidOwner' = "cli"
    /\ cliPdeathsig' = FALSE
    /\ watcher' = IF DeathBinding = "watcher" THEN "wait_pid" ELSE "none"
    /\ wrapperPipeOpen' = (DeathBinding = "watcher")
    /\ cliPipeOpen' = (DeathBinding = "watcher")
    /\ watcherPipeMsg' = "empty"
    /\ followPc' = IF DeathBinding = "watcher" /\ FollowBeforeStdoutEof THEN "watching" ELSE "none"
    /\ targetSet' = (HasForwarder /\ SignalKind /= "pidfd")
    /\ pidfdTarget' = "none"
    /\ fwdPc' = IF HasForwarder THEN "idle" ELSE "none"
    /\ fwdLoadedKind' = "none"
    /\ UNCHANGED <<grandchildHoldsStdout, pendingTermSig, switchesLeft,
                   stoppingForSwitch, foreignSignalled, foreignSignalBy>>

\* Linux OwnedChild::spawn opens pidfd immediately after Command::spawn.
\* On ESRCH (pidOwner = "free"), proc.rs returns SignalHandle::Disarmed and refuses to arm
\* a raw PID. If keep_ended_children() was omitted and KernelReusePid ran first, pidfd_open
\* binds to the foreign process!
WrapperOpenPidfdOk ==
    /\ wrapper = "opening_pidfd"
    /\ wrapper' = "running"
    /\ IF pidOwner = "free" THEN
           /\ pidfdTarget' = "disarmed"
           /\ targetSet' = FALSE
       ELSE
           /\ pidfdTarget' = pidOwner
           /\ targetSet' = HasForwarder
    /\ UNCHANGED <<cli, pidOwner, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   fwdPc, fwdLoadedKind, pendingTermSig, switchesLeft, stoppingForSwitch,
                   foreignSignalled, foreignSignalBy>>

\* Linux fallback when pidfd_open fails with ENOSYS / EMFILE / ENFILE (distinct from ESRCH).
WrapperOpenPidfdFail ==
    /\ AllowPidfdFail
    /\ wrapper = "opening_pidfd"
    /\ pidOwner /= "free"
    /\ wrapper' = "running"
    /\ pidfdTarget' = "fallback_locked"
    /\ targetSet' = HasForwarder
    /\ UNCHANGED <<cli, pidOwner, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   fwdPc, fwdLoadedKind, pendingTermSig, switchesLeft, stoppingForSwitch,
                   foreignSignalled, foreignSignalBy>>

(***************************************************************************)
(* 2. CLI lifecycle (pre-exec become_cli, grandchild, exit)                *)
(***************************************************************************)

CliSetPdeathsig ==
    /\ DeathBinding = "pdeathsig"
    /\ cli = "pre_exec"
    /\ ~cliPdeathsig
    /\ cliPdeathsig' = TRUE
    /\ UNCHANGED <<wrapper, cli, pidOwner, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

CliCheckParentAndExec ==
    /\ DeathBinding = "pdeathsig"
    /\ cli = "pre_exec"
    /\ cliPdeathsig
    /\ IF wrapper = "dead" THEN
           /\ cli' = "reaped"
           /\ pidOwner' = "free"
       ELSE
           /\ cli' = "alive"
           /\ UNCHANGED pidOwner
    /\ UNCHANGED <<wrapper, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

CliTellWatcherAndExec ==
    /\ DeathBinding = "watcher"
    /\ cli = "pre_exec"
    /\ cliPipeOpen
    /\ cli' = "alive"
    /\ cliPipeOpen' = FALSE
    /\ watcherPipeMsg' = IF watcherPipeMsg = "empty" THEN "pid" ELSE "pid_ended"
    /\ UNCHANGED <<wrapper, pidOwner, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, followPc, targetSet, pidfdTarget, fwdPc,
                   fwdLoadedKind, pendingTermSig, switchesLeft, stoppingForSwitch,
                   foreignSignalled, foreignSignalBy>>

CliDieInPreExec ==
    /\ cli = "pre_exec"
    /\ IF AutoReapOnExit THEN
           /\ cli' = "reaped"
           /\ pidOwner' = "free"
       ELSE
           /\ cli' = "zombie"
           /\ UNCHANGED pidOwner
    /\ cliPipeOpen' = FALSE
    /\ UNCHANGED <<wrapper, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, watcherPipeMsg, followPc, targetSet,
                   pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig, switchesLeft,
                   stoppingForSwitch, foreignSignalled, foreignSignalBy>>

CliSpawnGrandchild ==
    /\ AllowGrandchild
    /\ Mode \in {"observed", "switched"}
    /\ cli = "alive"
    /\ ~grandchildHoldsStdout
    /\ grandchildHoldsStdout' = TRUE
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

GrandchildExit ==
    /\ grandchildHoldsStdout
    /\ grandchildHoldsStdout' = FALSE
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

CliExit ==
    /\ cli = "alive"
    /\ IF AutoReapOnExit THEN
           /\ cli' = "reaped"
           /\ pidOwner' = "free"
       ELSE
           /\ cli' = "zombie"
           /\ UNCHANGED pidOwner
    /\ UNCHANGED <<wrapper, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

(***************************************************************************)
(* 3. Kernel PID reuse                                                     *)
(***************************************************************************)

KernelReusePid ==
    /\ pidOwner = "free"
    /\ cli = "reaped"
    /\ pidOwner' = "foreign"
    /\ UNCHANGED <<wrapper, cli, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

(***************************************************************************)
(* 4. Caller actions (termination signal, SIGKILL at every step)           *)
(***************************************************************************)

CallerSendTermSignal ==
    /\ wrapper \notin {"init", "exited", "dead"}
    /\ HasForwarder
    /\ ~pendingTermSig
    /\ pendingTermSig' = TRUE
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   grandchildHoldsStdout, watcher, wrapperPipeOpen, cliPipeOpen,
                   watcherPipeMsg, followPc, targetSet, pidfdTarget, fwdPc,
                   fwdLoadedKind, switchesLeft, stoppingForSwitch,
                   foreignSignalled, foreignSignalBy>>

CallerSigkillWrapper ==
    /\ wrapper \notin {"exited", "dead"}
    /\ wrapper' = "dead"
    /\ fwdPc' = IF fwdPc = "none" THEN "none" ELSE "dead"
    /\ fwdLoadedKind' = "none"
    /\ followPc' = IF followPc = "none" THEN "none" ELSE "dead"
    /\ wrapperPipeOpen' = FALSE
    /\ pendingTermSig' = FALSE
    /\ IF cliPdeathsig /\ cli \in {"pre_exec", "alive"} THEN
           /\ cli' = "reaped"
           /\ pidOwner' = "free"
           /\ cliPipeOpen' = FALSE
       ELSE IF cli = "zombie" THEN
           /\ cli' = "reaped"
           /\ pidOwner' = "free"
           /\ UNCHANGED cliPipeOpen
       ELSE
           UNCHANGED <<cli, pidOwner, cliPipeOpen>>
    /\ UNCHANGED <<cliPdeathsig, sigchldIgnored, grandchildHoldsStdout, watcher,
                   watcherPipeMsg, targetSet, pidfdTarget, switchesLeft,
                   stoppingForSwitch, foreignSignalled, foreignSignalBy>>

(***************************************************************************)
(* 5. Watcher (/bin/sh StandIn) and macOS follow thread                    *)
(***************************************************************************)

WatcherReadPid ==
    /\ watcher = "wait_pid"
    /\ watcherPipeMsg \in {"pid", "pid_ended"}
    /\ watcher' = "armed"
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   grandchildHoldsStdout, wrapperPipeOpen, cliPipeOpen,
                   watcherPipeMsg, followPc, targetSet, pidfdTarget, fwdPc,
                   fwdLoadedKind, pendingTermSig, switchesLeft, stoppingForSwitch,
                   foreignSignalled, foreignSignalBy>>

WatcherReadEnded ==
    /\ watcher = "armed"
    /\ watcherPipeMsg = "pid_ended"
    /\ watcher' = "done"
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   grandchildHoldsStdout, wrapperPipeOpen, cliPipeOpen,
                   watcherPipeMsg, followPc, targetSet, pidfdTarget, fwdPc,
                   fwdLoadedKind, pendingTermSig, switchesLeft, stoppingForSwitch,
                   foreignSignalled, foreignSignalBy>>

WatcherPipeEofBeforePid ==
    /\ watcher = "wait_pid"
    /\ ~wrapperPipeOpen
    /\ ~cliPipeOpen
    /\ watcherPipeMsg \in {"empty", "ended"}
    /\ watcher' = "done"
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   grandchildHoldsStdout, wrapperPipeOpen, cliPipeOpen,
                   watcherPipeMsg, followPc, targetSet, pidfdTarget, fwdPc,
                   fwdLoadedKind, pendingTermSig, switchesLeft, stoppingForSwitch,
                   foreignSignalled, foreignSignalBy>>

WatcherFireKill ==
    /\ watcher = "armed"
    /\ ~wrapperPipeOpen
    /\ ~cliPipeOpen
    /\ watcherPipeMsg = "pid"
    /\ watcher' = "done"
    /\ SignalRawPid("watcher")
    /\ UNCHANGED <<wrapper, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   wrapperPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch>>

FollowDisarmOnCliExit ==
    /\ followPc = "watching"
    /\ wrapper \notin {"exited", "dead"}
    /\ cli \in {"zombie", "reaped"}
    /\ watcherPipeMsg' = AppendEnded(watcherPipeMsg)
    /\ wrapperPipeOpen' = FALSE
    /\ followPc' = "done"
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   grandchildHoldsStdout, watcher, cliPipeOpen, targetSet,
                   pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig, switchesLeft,
                   stoppingForSwitch, foreignSignalled, foreignSignalBy>>

FollowGiveUpEarly ==
    /\ AllowWaitFail
    /\ FollowCanGiveUpEarly
    /\ followPc = "watching"
    /\ wrapper \notin {"exited", "dead"}
    /\ cli = "alive"
    /\ watcherPipeMsg' = AppendEnded(watcherPipeMsg)
    /\ wrapperPipeOpen' = FALSE
    /\ followPc' = "done"
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   grandchildHoldsStdout, watcher, cliPipeOpen, targetSet,
                   pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig, switchesLeft,
                   stoppingForSwitch, foreignSignalled, foreignSignalBy>>

(***************************************************************************)
(* 6. Signal-forwarder thread                                              *)
(***************************************************************************)

\* Unsynchronized load (old `main` with `AtomicU32`).
FwdLoadTarget ==
    /\ SignalKind = "raw_pid"
    /\ fwdPc = "idle"
    /\ wrapper \notin {"exited", "dead"}
    /\ targetSet
    /\ pendingTermSig
    /\ fwdPc' = "loaded"
    /\ fwdLoadedKind' = "raw"
    /\ pendingTermSig' = FALSE
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   grandchildHoldsStdout, watcher, wrapperPipeOpen, cliPipeOpen,
                   watcherPipeMsg, followPc, targetSet, pidfdTarget,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

FwdSendLoaded ==
    /\ fwdPc = "loaded"
    /\ wrapper \notin {"exited", "dead"}
    /\ fwdPc' = "idle"
    /\ fwdLoadedKind' = "none"
    /\ SignalRawPid("forwarder")
    /\ UNCHANGED <<wrapper, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, pendingTermSig, switchesLeft,
                   stoppingForSwitch>>

\* Synchronized pidfd send: Linux SignalForwarder holds ForwardSlot lock across target
\* lookup, pending-flag consumption, and pidfd_send_signal (preventing stale-target loss).
FwdSendPidfdLocked ==
    /\ SignalKind = "pidfd"
    /\ pidfdTarget \in {"cli", "foreign"}
    /\ fwdPc = "idle"
    /\ wrapper \notin {"exited", "dead"}
    /\ targetSet
    /\ pendingTermSig
    /\ pendingTermSig' = FALSE
    /\ SignalPidfdKind(pidfdTarget, "forwarder")
    /\ UNCHANGED <<wrapper, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, switchesLeft,
                   stoppingForSwitch>>

\* Mutex-locked send: macOS single-owner, PR #108, or Linux pidfd_open ENOSYS/EMFILE fallback.
FwdSendLocked ==
    /\ (SignalKind = "locked_pid" \/ (SignalKind = "pidfd" /\ pidfdTarget = "fallback_locked"))
    /\ fwdPc = "idle"
    /\ wrapper \notin {"exited", "dead"}
    /\ targetSet
    /\ pendingTermSig
    /\ pendingTermSig' = FALSE
    /\ SignalRawPid("forwarder")
    /\ UNCHANGED <<wrapper, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, switchesLeft,
                   stoppingForSwitch>>

(***************************************************************************)
(* 7. Wrapper normal exit path and early terminate / switch path           *)
(***************************************************************************)

WrapperBeginExit ==
    /\ wrapper = "running"
    /\ \/ (Mode \in {"observed", "switched"} /\ cli \in {"zombie", "reaped"} /\ ~grandchildHoldsStdout)
       \/ (Mode \in {"observed", "switched", "foreground"} /\ cli \in {"alive", "zombie", "reaped"} /\ ~grandchildHoldsStdout)
       \/ (Mode = "check" /\ cli \in {"zombie", "reaped"})
    /\ IF ReapBeforeRelease THEN
           wrapper' = "reaping"
       ELSE IF DeathBinding = "watcher" THEN
           wrapper' = "releasing"
       ELSE IF HasForwarder /\ ClearTargetBeforeReap THEN
           wrapper' = "wait_unreaped"
       ELSE
           wrapper' = "reaping"
    /\ UNCHANGED <<cli, pidOwner, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

WrapperReleaseWatcher ==
    /\ wrapper = "releasing"
    /\ IF FollowBeforeStdoutEof THEN
           /\ followPc = "done"
           /\ watcher = "done"
           /\ wrapper' = IF HasForwarder /\ ClearTargetBeforeReap /\ targetSet THEN "wait_unreaped" ELSE "reaping"
           /\ UNCHANGED <<wrapperPipeOpen, watcherPipeMsg>>
       ELSE
           /\ cli \in {"zombie", "reaped"}
           /\ watcherPipeMsg' = AppendEnded(watcherPipeMsg)
           /\ wrapperPipeOpen' = FALSE
           /\ wrapper' = IF HasForwarder /\ ClearTargetBeforeReap /\ targetSet THEN "wait_unreaped" ELSE "reaping"
    /\ UNCHANGED <<cli, pidOwner, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, cliPipeOpen, followPc, targetSet, pidfdTarget, fwdPc,
                   fwdLoadedKind, pendingTermSig, switchesLeft, stoppingForSwitch,
                   foreignSignalled, foreignSignalBy>>

WrapperWaitUnreapedOk ==
    /\ wrapper = "wait_unreaped"
    /\ WitnessLetGo
    /\ cli \in {"zombie", "reaped"}
    /\ wrapper' = "clearing"
    /\ UNCHANGED <<cli, pidOwner, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

WrapperWaitUnreapedFail ==
    /\ AllowWaitFail
    /\ wrapper = "wait_unreaped"
    /\ WitnessLetGo
    /\ cli \in {"zombie", "reaped"}
    /\ IF WaitFailReapsBeforeClear THEN
           /\ cli' = "reaped"
           /\ pidOwner' = IF pidOwner = "cli" THEN "free" ELSE pidOwner
           /\ wrapper' = "clearing"
           /\ UNCHANGED targetSet
       ELSE
           /\ cli' = "reaped"
           /\ pidOwner' = IF pidOwner = "cli" THEN "free" ELSE pidOwner
           /\ targetSet' = FALSE
           /\ wrapper' = "reaping"
    /\ UNCHANGED <<cliPdeathsig, sigchldIgnored, grandchildHoldsStdout, watcher,
                   wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig, switchesLeft,
                   stoppingForSwitch, foreignSignalled, foreignSignalBy>>

\* `look_ahead` in a foreground run: waitid(WNOWAIT) says that the CLI has stopped or gone on. The
\* model has no stopped CLI, because one can end like any other.
WrapperSeeStop ==
    /\ HasWitness
    /\ wrapper = "wait_unreaped"
    /\ cli = "alive"
    /\ wrapper' = "taking_stop"
    /\ UNCHANGED <<cli, pidOwner, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

\* `OwnedChild::take` of that news, a step of its own, so the CLI can have ended since. The witness
\* still runs. waitpid(WUNTRACED) would reap the CLI here. waitid without WEXITED leaves it to the
\* next look.
WrapperTakeStop ==
    /\ wrapper = "taking_stop"
    /\ IF StopNewsCanReap /\ cli \in {"zombie", "reaped"} THEN
           /\ cli' = "reaped"
           /\ pidOwner' = IF pidOwner = "cli" THEN "free" ELSE pidOwner
           /\ targetSet' = FALSE
           /\ wrapper' = "reaping"
       ELSE
           /\ wrapper' = "wait_unreaped"
           /\ UNCHANGED <<cli, pidOwner, targetSet>>
    /\ UNCHANGED <<cliPdeathsig, sigchldIgnored, grandchildHoldsStdout, watcher,
                   wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig, switchesLeft,
                   stoppingForSwitch, foreignSignalled, foreignSignalBy>>

WrapperClearTarget ==
    /\ wrapper = "clearing"
    /\ targetSet' = FALSE
    /\ wrapper' = "reaping"
    /\ UNCHANGED <<cli, pidOwner, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig, switchesLeft,
                   stoppingForSwitch, foreignSignalled, foreignSignalBy>>

WrapperReap ==
    /\ wrapper = "reaping"
    /\ cli \in {"zombie", "reaped"}
    /\ (DeathBinding /= "watcher" \/ ReapBeforeRelease \/ watcher = "done")
    /\ cli' = "reaped"
    /\ pidOwner' = IF pidOwner = "cli" THEN "free" ELSE pidOwner
    /\ wrapper' = "post_reap"
    /\ UNCHANGED <<cliPdeathsig, sigchldIgnored, grandchildHoldsStdout, watcher,
                   wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

WrapperPostReapRelease ==
    /\ wrapper = "post_reap"
    /\ ReapBeforeRelease
    /\ DeathBinding = "watcher"
    /\ wrapperPipeOpen
    /\ watcherPipeMsg' = AppendEnded(watcherPipeMsg)
    /\ wrapperPipeOpen' = FALSE
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   grandchildHoldsStdout, watcher, cliPipeOpen, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch, foreignSignalled, foreignSignalBy>>

\* Early stop (OwnedChild::terminate / Drop / old proc::terminate):
\* Covers observed early error/drop (including macOS `following.take()`), switched
\* handoff/failure, and check timeout/answered.
WrapperStartTerminate ==
    /\ wrapper = "running"
    /\ Mode \in {"observed", "switched", "check"}
    /\ cli \in {"alive", "zombie", "reaped"}
    /\ IF SingleOwnerTerminate THEN
           /\ targetSet' = FALSE
           /\ IF SignalKind = "pidfd" /\ pidfdTarget \in {"cli", "foreign"} THEN
                  /\ SignalPidfdKind(pidfdTarget, "wrapper_terminate")
                  /\ wrapper' = "reaping"
              ELSE IF SignalKind = "pidfd" /\ pidfdTarget = "disarmed" THEN
                  /\ UNCHANGED <<cli, pidOwner, cliPipeOpen, foreignSignalled, foreignSignalBy>>
                  /\ wrapper' = "reaping"
              ELSE IF SignalKind = "win_handle" THEN
                  /\ SignalWinHandle
                  /\ wrapper' = "reaping"
              ELSE IF DeathBinding = "watcher" THEN
                  \* macOS StandIn terminate: signal under lock, then release watcher before reap.
                  /\ IF cli \in {"pre_exec", "alive"} THEN SignalRawPid("wrapper_terminate")
                     ELSE UNCHANGED <<cli, pidOwner, cliPipeOpen, foreignSignalled, foreignSignalBy>>
                  /\ wrapper' = "releasing"
              ELSE
                  \* Locked single-owner terminate: try_wait + signal atomically under lock.
                  /\ IF cli \in {"pre_exec", "alive"} THEN SignalRawPid("wrapper_terminate")
                     ELSE UNCHANGED <<cli, pidOwner, cliPipeOpen, foreignSignalled, foreignSignalBy>>
                  /\ wrapper' = "reaping"
       ELSE
           /\ targetSet' = IF ClearTargetBeforeReap THEN FALSE ELSE targetSet
           /\ IF cli \in {"pre_exec", "alive"} THEN
                  /\ wrapper' = "stopping_trywait"
                  /\ UNCHANGED <<cli, pidOwner, cliPipeOpen, foreignSignalled, foreignSignalBy>>
              ELSE
                  /\ cli' = "reaped"
                  /\ pidOwner' = IF pidOwner = "cli" THEN "free" ELSE pidOwner
                  /\ wrapper' = "post_reap"
                  /\ UNCHANGED <<cliPipeOpen, foreignSignalled, foreignSignalBy>>
    /\ stoppingForSwitch' = (Mode = "switched" /\ switchesLeft > 0)
    /\ UNCHANGED <<cliPdeathsig, sigchldIgnored, grandchildHoldsStdout, watcher,
                   wrapperPipeOpen, watcherPipeMsg, followPc,
                   pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig, switchesLeft>>

WrapperTerminateSendRaw ==
    /\ wrapper = "stopping_trywait"
    /\ wrapper' = "reaping"
    /\ SignalRawPid("wrapper_terminate")
    /\ UNCHANGED <<cliPdeathsig, sigchldIgnored, grandchildHoldsStdout, watcher,
                   wrapperPipeOpen, watcherPipeMsg, followPc,
                   targetSet, pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig,
                   switchesLeft, stoppingForSwitch>>

\* codex::drain stops a CLI that ends by itself once its stdin has ended. A grandchild may still hold
\* its stdout then. OwnedChild::try_wait releases the watcher first and then reaps:
\* - A locked PID is reaped and cleared under one lock.
\* - With a pidfd, the target is cleared after the reap. It names the ended process, never its PID.
\* A CLI that does not end in time goes through WrapperStartTerminate.
WrapperTryWaitForSwitch ==
    /\ wrapper = "running"
    /\ Mode = "switched"
    /\ SingleOwnerTerminate
    /\ switchesLeft > 0
    /\ cli \in {"zombie", "reaped"}
    /\ stoppingForSwitch' = TRUE
    /\ IF DeathBinding = "watcher" THEN
           /\ wrapper' = "releasing"
           /\ UNCHANGED <<cli, pidOwner, targetSet>>
       ELSE
           /\ cli' = "reaped"
           /\ pidOwner' = IF pidOwner = "cli" THEN "free" ELSE pidOwner
           /\ IF SignalKind = "pidfd" /\ pidfdTarget \in {"cli", "foreign"} THEN
                  /\ wrapper' = "clearing"
                  /\ UNCHANGED targetSet
              ELSE
                  /\ wrapper' = "reaping"
                  /\ targetSet' = FALSE
    /\ UNCHANGED <<cliPdeathsig, sigchldIgnored, grandchildHoldsStdout, watcher,
                   wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, followPc,
                   pidfdTarget, fwdPc, fwdLoadedKind, pendingTermSig, switchesLeft,
                   foreignSignalled, foreignSignalBy>>

\* Each CLI gets a watcher of its own.
WrapperSwitchRespawn ==
    /\ wrapper = "post_reap"
    /\ stoppingForSwitch
    /\ switchesLeft > 0
    /\ wrapper' = IF SignalKind = "pidfd" THEN "opening_pidfd" ELSE "running"
    /\ switchesLeft' = switchesLeft - 1
    /\ stoppingForSwitch' = FALSE
    /\ cli' = IF DeathBinding \in {"pdeathsig", "watcher"} THEN "pre_exec" ELSE "alive"
    /\ pidOwner' = "cli"
    /\ cliPdeathsig' = FALSE
    /\ targetSet' = (HasForwarder /\ SignalKind /= "pidfd")
    /\ pidfdTarget' = "none"
    /\ watcher' = IF DeathBinding = "watcher" THEN "wait_pid" ELSE "none"
    /\ wrapperPipeOpen' = (DeathBinding = "watcher")
    /\ cliPipeOpen' = (DeathBinding = "watcher")
    /\ watcherPipeMsg' = "empty"
    /\ followPc' = IF DeathBinding = "watcher" /\ FollowBeforeStdoutEof THEN "watching" ELSE "none"
    /\ UNCHANGED <<sigchldIgnored, grandchildHoldsStdout, fwdPc, fwdLoadedKind,
                   pendingTermSig, foreignSignalled, foreignSignalBy>>

WrapperExit ==
    /\ wrapper = "post_reap"
    /\ ~stoppingForSwitch
    /\ (DeathBinding /= "watcher" \/ (~wrapperPipeOpen /\ watcher = "done"))
    /\ wrapper' = "exited"
    /\ fwdPc' = IF fwdPc = "none" THEN "none" ELSE "dead"
    /\ fwdLoadedKind' = "none"
    /\ followPc' = IF followPc = "none" THEN "none" ELSE "done"
    /\ UNCHANGED <<cli, pidOwner, cliPdeathsig, sigchldIgnored, grandchildHoldsStdout,
                   watcher, wrapperPipeOpen, cliPipeOpen, watcherPipeMsg, targetSet,
                   pidfdTarget, pendingTermSig, switchesLeft, stoppingForSwitch,
                   foreignSignalled, foreignSignalBy>>

(***************************************************************************)
(* 8. Signal witness of a foreground run (Linux)                           *)
(*                                                                         *)
(* It only stops and continues the CLI, so `cli` keeps its state. It opens *)
(* a pidfd from the numeric PID that the wrapper wrote to it, and signals  *)
(* nothing without one. A look starts only when poll() timed out, so the   *)
(* wrapper still held the pipe after the pidfd was open.                   *)
(***************************************************************************)

WrapperMeetWitness ==
    /\ HasWitness
    /\ wrapper = "running"
    /\ witness = "none"
    /\ witness' = "met"
    /\ UNCHANGED <<lifecycleVars, witnessTarget>>

WitnessOpenPidfdOk ==
    /\ witness = "met"
    /\ witness' = "idle"
    /\ witnessTarget' = IF pidOwner = "free" THEN "disarmed" ELSE pidOwner
    /\ UNCHANGED lifecycleVars

WitnessOpenPidfdFail ==
    /\ AllowPidfdFail
    /\ witness = "met"
    /\ witness' = "idle"
    /\ witnessTarget' = "disarmed"
    /\ UNCHANGED lifecycleVars

WitnessBeginLook ==
    /\ witness = "idle"
    /\ witnessTarget \in {"cli", "foreign"}
    /\ wrapper \notin {"exited", "dead"}
    /\ witness' = "looking"
    /\ UNCHANGED <<lifecycleVars, witnessTarget>>

WitnessSignal ==
    /\ witness = "looking"
    /\ witness' = "idle"
    /\ IF witnessTarget = "foreign" THEN
           /\ foreignSignalled' = TRUE
           /\ foreignSignalBy' = "witness"
       ELSE
           UNCHANGED <<foreignSignalled, foreignSignalBy>>
    /\ UNCHANGED <<wrapper, cli, pidOwner, cliPdeathsig, sigchldIgnored,
                   grandchildHoldsStdout, watcher, wrapperPipeOpen, cliPipeOpen,
                   watcherPipeMsg, followPc, targetSet, pidfdTarget, fwdPc,
                   fwdLoadedKind, pendingTermSig, switchesLeft, stoppingForSwitch,
                   witnessTarget>>

\* `OwnedChild::news`: waitid(WNOWAIT) says that the CLI has ended, or fails. The witness is
\* killed and reaped then, before the waitpid that can reap the CLI.
WrapperEndWitness ==
    /\ wrapper = "wait_unreaped"
    /\ ~WitnessLetGo
    /\ (cli \in {"zombie", "reaped"} \/ AllowWaitFail)
    /\ witness' = "done"
    /\ UNCHANGED <<lifecycleVars, witnessTarget>>

\* Its stdin closes with the wrapper.
WitnessEof ==
    /\ witness \in {"met", "idle"}
    /\ wrapper \in {"exited", "dead"}
    /\ witness' = "done"
    /\ UNCHANGED <<lifecycleVars, witnessTarget>>

Done ==
    /\ wrapper \in {"exited", "dead"}
    /\ WitnessLetGo
    /\ cli \in {"none", "reaped"}
    /\ watcher \in {"none", "done"}
    /\ ~grandchildHoldsStdout
    /\ UNCHANGED vars

LifecycleStep ==
    \/ WrapperSpawn
    \/ WrapperOpenPidfdOk
    \/ WrapperOpenPidfdFail
    \/ CliSetPdeathsig
    \/ CliCheckParentAndExec
    \/ CliTellWatcherAndExec
    \/ CliDieInPreExec
    \/ CliSpawnGrandchild
    \/ GrandchildExit
    \/ CliExit
    \/ KernelReusePid
    \/ CallerSendTermSignal
    \/ CallerSigkillWrapper
    \/ WatcherReadPid
    \/ WatcherReadEnded
    \/ WatcherPipeEofBeforePid
    \/ WatcherFireKill
    \/ FollowDisarmOnCliExit
    \/ FollowGiveUpEarly
    \/ FwdLoadTarget
    \/ FwdSendLoaded
    \/ FwdSendPidfdLocked
    \/ FwdSendLocked
    \/ WrapperBeginExit
    \/ WrapperReleaseWatcher
    \/ WrapperSeeStop
    \/ WrapperTakeStop
    \/ WrapperWaitUnreapedOk
    \/ WrapperWaitUnreapedFail
    \/ WrapperClearTarget
    \/ WrapperReap
    \/ WrapperPostReapRelease
    \/ WrapperStartTerminate
    \/ WrapperTerminateSendRaw
    \/ WrapperTryWaitForSwitch
    \/ WrapperSwitchRespawn
    \/ WrapperExit

WitnessStep ==
    \/ WrapperMeetWitness
    \/ WitnessOpenPidfdOk
    \/ WitnessOpenPidfdFail
    \/ WitnessBeginLook
    \/ WitnessSignal
    \/ WrapperEndWitness
    \/ WitnessEof

Next ==
    \/ (LifecycleStep /\ UNCHANGED witnessVars)
    \/ WitnessStep
    \/ Done

Spec == Init /\ [][Next]_vars

\* Fairness spec for verifying #106: the wrapper, macOS follow thread, and watcher make
\* progress whenever enabled, while a grandchild holding stdout (`GrandchildExit`) is NOT
\* assumed to exit.
LiveSpec ==
    /\ Spec
    /\ WF_lifecycleVars(FollowDisarmOnCliExit)
    /\ WF_lifecycleVars(WrapperBeginExit)
    /\ WF_lifecycleVars(WrapperReleaseWatcher)
    /\ WF_lifecycleVars(WatcherReadPid)
    /\ WF_lifecycleVars(WatcherReadEnded)
    /\ WF_lifecycleVars(WatcherPipeEofBeforePid)

(***************************************************************************)
(* Safety invariants and #106 progress property                            *)
(***************************************************************************)

WatcherCanStillKill ==
    \/ (watcher \in {"wait_pid", "armed"} /\ watcherPipeMsg = "pid")
    \/ (watcher = "wait_pid" /\ watcherPipeMsg = "empty" /\ cli = "pre_exec" /\ cliPipeOpen)

WatcherHasCliPid ==
    watcher = "armed" \/ (watcher = "wait_pid" /\ watcherPipeMsg = "pid")

\* Invariant 1: No actor ever signals a process harness-switch does not own.
NoForeignSignal == ~foreignSignalled

\* Invariant 1b: No in-process wrapper actor (terminate or forwarder) ever signals a foreign process.
NoWrapperForeignSignal == foreignSignalBy \notin {"wrapper_terminate", "forwarder"}

\* Invariant 1c: The signal witness never signals a foreign process, whatever the others do.
NoWitnessForeignSignal == foreignSignalBy /= "witness"

\* Invariant 2: Once the wrapper is dead, no CLI is left running without a kernel death-signal
\* or an armed watcher that will kill it.
NoOrphan ==
    (wrapper = "dead" /\ cli = "alive") => (cliPdeathsig \/ WatcherCanStillKill)

\* Invariant 3 (#96): The wrapper never reaps an observed CLI while its watcher still holds
\* (or has buffered in its pipe) the CLI's raw PID.
NoReapWhileWatcherArmed ==
    (wrapper = "post_reap" /\ DeathBinding = "watcher") => ~WatcherHasCliPid

\* Temporal property (#106): Once the CLI exits (zombie) while a grandchild still holds stdout,
\* the watcher must eventually disarm without waiting for the grandchild to exit.
WatcherDisarmsDespiteGrandchild ==
    []((wrapper = "running" /\ cli = "zombie" /\ grandchildHoldsStdout) =>
        <>(watcher \in {"none", "done"} \/ wrapper /= "running"))

====
