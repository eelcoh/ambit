app [run!] { pf: platform "./platform/main.roc" }

import pf.Host

run! : Str, List(U8), List((Str, Str)) => Str
run! = |text, bytes, pairs| {
    if text == "crash" {
        _ = Str.repeat("leak-me-before-crash-", 20)
        crash "intentional abi crash"
    } else if text == "oom" {
        U64.to_str(Str.count_utf8_bytes(Str.repeat("0123456789abcdef", List.len(bytes))))
    } else if text == "timeout" {
        U64.to_str(spin(List.len(bytes) * 1_000_000, 0))
    } else if text == "overflow" {
        held = Str.repeat("keep-on-ring-", List.len(bytes))
        U64.to_str(recurse_stack(List.len(bytes) * 10_000, held))
    } else {
        echoed = match Host.echo!(text) {
            Ok(s) => s
            Err(HostErr(e)) => "err:${e}"
        }
        pair_summary =
            List.fold(
                pairs,
                "",
                |acc, (k, v)| if Str.is_empty(acc) { "${k}=${v}" } else { "${acc},${k}=${v}" },
            )
        "${echoed}|bytes=${U64.to_str(List.len(bytes))}|pairs=${pair_summary}"
    }
}

spin : U64, U64 -> U64
spin = |remaining, acc| {
    if remaining == 0 {
        acc
    } else {
        step = Str.count_utf8_bytes(Str.repeat(U64.to_str(remaining), 8))
        spin(remaining - 1, acc + step)
    }
}

recurse_stack : U64, Str -> U64
recurse_stack = |depth, held| {
    if depth == 0 {
        Str.count_utf8_bytes(held)
    } else {
        label = U64.to_str(depth)
        recurse_stack(depth - 1, held) + Str.count_utf8_bytes(label)
    }
}
