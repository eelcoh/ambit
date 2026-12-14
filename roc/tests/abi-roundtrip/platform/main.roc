platform ""
    requires {
        run! : Str, List(U8), List((Str, Str)) => Str
    }
    exposes [Host]
    packages {}
    provides { "roc_abi_run": run_for_host! }
    hosted {
        "roc_abi_echo": Host.echo!,
    }
    targets: {
        inputs_dir: "targets/",
        x64glibc: { inputs: [app], output: Archive },
        arm64glibc: { inputs: [app], output: Archive },
        x64musl: { inputs: [app], output: Archive },
        arm64musl: { inputs: [app], output: Archive },
        x64mac: { inputs: [app], output: Archive },
        arm64mac: { inputs: [app], output: Archive },
    }

import Host

run_for_host! : Str, List(U8), List((Str, Str)) => Str
run_for_host! = run!
