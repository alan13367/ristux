//! What `help NAME` says about the commands of the shell.

/// The name, the arguments, and what it does.
pub const TEXTS: &[(&str, &str, &str)] = &[
    (
        ".",
        "FILE [ARG]...",
        "Run the commands of a file in this shell.",
    ),
    (":", "[ARG]...", "Do nothing, with success."),
    ("[", "EXPRESSION ]", "The same as 'test'."),
    (
        "alias",
        "[-p] [NAME[=VALUE]]...",
        "Set or show other names for commands.",
    ),
    (
        "bg",
        "[JOB]...",
        "Let stopped jobs go on in the background.",
    ),
    ("bind", "[-lpsv]", "Show the keys of the line editor."),
    ("break", "[N]", "Leave N loops."),
    (
        "builtin",
        "NAME [ARG]...",
        "Run a command of the shell, also if a function has its name.",
    ),
    (
        "caller",
        "[N]",
        "Show the line and the file that called this function.",
    ),
    (
        "cd",
        "[-L|-P] [DIRECTORY]",
        "Change the directory: to HOME without one, and back with '-'.",
    ),
    (
        "command",
        "[-pVv] NAME [ARG]...",
        "Run a command instead of a function, or show what it is.",
    ),
    (
        "compgen",
        "[-abcdfv] [-W WORDS] [WORD]",
        "Show how a word could go on.",
    ),
    (
        "complete",
        "[-pr] [-F FUNCTION] [-W WORDS] [NAME]...",
        "Say how arguments of a command go on.",
    ),
    (
        "compopt",
        "[-o OPTION] [NAME]...",
        "Change options of 'complete'.",
    ),
    (
        "continue",
        "[N]",
        "Go on with the next round of the N-th loop.",
    ),
    (
        "declare",
        "[-aAfFgilnrtux] [-p] [NAME[=VALUE]]...",
        "Set variables and their properties, or show them.",
    ),
    (
        "dirs",
        "[-clpv] [+N] [-N]",
        "Show the directories that 'pushd' keeps.",
    ),
    (
        "disown",
        "[-ahr] [JOB]...",
        "Forget jobs, so that they go on after the shell.",
    ),
    ("echo", "[-neE] [ARG]...", "Write the arguments."),
    (
        "enable",
        "[-an] [NAME]...",
        "Turn commands of the shell on or off.",
    ),
    ("eval", "[ARG]...", "Run the arguments as a command."),
    (
        "exec",
        "[-cl] [-a NAME] [COMMAND [ARG]...]",
        "Replace the shell by a program, or keep redirections.",
    ),
    ("exit", "[STATUS]", "End the shell."),
    (
        "export",
        "[-fnp] [NAME[=VALUE]]...",
        "Pass variables on to the programs that start later.",
    ),
    ("false", "", "Do nothing, without success."),
    (
        "fc",
        "[-lnr] [FIRST] [LAST]",
        "Show commands from the history.",
    ),
    ("fg", "[JOB]", "Bring a job to the front."),
    (
        "getopts",
        "OPTIONS NAME [ARG]...",
        "Take the next option of a script.",
    ),
    (
        "hash",
        "[-dlrt] [-p FILE] [NAME]...",
        "Show or forget where programs were found.",
    ),
    (
        "help",
        "[NAME]...",
        "Show the commands of the shell, or what one of them does.",
    ),
    ("history", "[-c] [N]", "Show the last commands."),
    ("jobs", "[-lnprs] [JOB]...", "Show the jobs of this shell."),
    (
        "kill",
        "[-SIGNAL] PID|JOB... | -l",
        "Send a signal, or list all of them.",
    ),
    (
        "let",
        "EXPRESSION...",
        "Calculate, with success if the last result is not 0.",
    ),
    (
        "local",
        "[NAME[=VALUE]]...",
        "Make variables that end with the function.",
    ),
    ("logout", "[STATUS]", "End a login shell."),
    (
        "mapfile",
        "[-t] [-d DELIMITER] [-n COUNT] [-s COUNT] [-u FD] [ARRAY]",
        "Read lines into an array.",
    ),
    (
        "popd",
        "[-n] [+N] [-N]",
        "Go back to the directory before 'pushd'.",
    ),
    (
        "printf",
        "[-v NAME] FORMAT [ARG]...",
        "Write the arguments in a format.",
    ),
    (
        "pushd",
        "[-n] [DIRECTORY|+N|-N]",
        "Change the directory, and keep the old one.",
    ),
    ("pwd", "[-LP]", "Show the directory."),
    (
        "read",
        "[-ers] [-a ARRAY] [-d DELIMITER] [-n COUNT] [-p PROMPT] [-t SECONDS] [-u FD] [NAME]...",
        "Read a line, and put its words into variables.",
    ),
    (
        "readarray",
        "[-t] [-d DELIMITER] [-n COUNT] [-s COUNT] [-u FD] [ARRAY]",
        "The same as 'mapfile'.",
    ),
    (
        "readonly",
        "[-aAfp] [NAME[=VALUE]]...",
        "Make variables that cannot change.",
    ),
    (
        "return",
        "[STATUS]",
        "Leave a function, or a file that '.' runs.",
    ),
    (
        "set",
        "[-abefhkmnptuvxBCEHPT] [-o OPTION] [--] [ARG]...",
        "Set options, or the arguments $1, $2, and so on.",
    ),
    ("shift", "[N]", "Drop the first N arguments."),
    (
        "shopt",
        "[-opqsu] [NAME]...",
        "Set or show more options of the shell.",
    ),
    ("source", "FILE [ARG]...", "The same as '.'."),
    ("suspend", "[-f]", "Stop the shell until it gets SIGCONT."),
    (
        "test",
        "[EXPRESSION]",
        "Check files, texts, and numbers: -f FILE, -z TEXT, A = B, A -lt B, and others.",
    ),
    (
        "times",
        "",
        "Show the time that the shell and its programs took.",
    ),
    (
        "trap",
        "[-lp] [[COMMAND] SIGNAL...]",
        "Run a command when a signal comes, or at EXIT.",
    ),
    ("true", "", "Do nothing, with success."),
    (
        "type",
        "[-afptP] NAME...",
        "Show what a name means as a command.",
    ),
    (
        "typeset",
        "[-aAfFgilnrtux] [-p] [NAME[=VALUE]]...",
        "The same as 'declare'.",
    ),
    (
        "ulimit",
        "[-SHa] [-cdfnstv] [LIMIT]",
        "Show or set limits for programs.",
    ),
    (
        "umask",
        "[-pS] [MODE]",
        "Show or set which rights new files do not get.",
    ),
    (
        "unalias",
        "[-a] NAME...",
        "Remove other names for commands.",
    ),
    ("unset", "[-fnv] NAME...", "Remove variables or functions."),
    (
        "wait",
        "[-fn] [-p NAME] [PID|JOB]...",
        "Wait for jobs to end, and return their status.",
    ),
];
