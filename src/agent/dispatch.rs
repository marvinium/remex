pub(crate) fn plan(parallel_safe: &[bool]) -> Vec<Vec<usize>> {
    let mut runs = Vec::new();
    let mut pending: Vec<usize> = Vec::new();
    for (i, &safe) in parallel_safe.iter().enumerate() {
        if safe {
            pending.push(i);
            continue;
        }
        flush(&mut pending, &mut runs);
        runs.push(vec![i]);
    }
    flush(&mut pending, &mut runs);
    runs
}

fn flush(pending: &mut Vec<usize>, runs: &mut Vec<Vec<usize>>) {
    if !pending.is_empty() {
        runs.push(std::mem::take(pending));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::agent::tool::Tool;
    use crate::agent::tools::{GlobTool, GrepTool, ReadTool, ShellTool, WriteTool};

    #[test]
    fn only_read_only_builtins_are_parallel_safe() {
        let cases: [(&dyn Tool, bool); 5] = [
            (&ReadTool, true),
            (&GrepTool, true),
            (&GlobTool, true),
            (&WriteTool, false),
            (&ShellTool, false),
        ];
        for (tool, safe) in cases {
            assert_eq!(tool.read_only(), safe, "{}", tool.name());
        }
    }

    #[test]
    fn safe_calls_run_together_and_every_other_call_runs_alone_in_declared_order() {
        let (p, s) = (true, false);
        let cases: &[(&[bool], &[&[usize]])] = &[
            (&[], &[]),
            (&[p, p, p], &[&[0, 1, 2]]),
            (&[p, p, s, p, p], &[&[0, 1], &[2], &[3, 4]]),
            (&[s, s], &[&[0], &[1]]),
            (&[s, p, s], &[&[0], &[1], &[2]]),
            (&[p, s, p, p, s, s, p, p], &[&[0], &[1], &[2, 3], &[4], &[5], &[6, 7]]),
        ];
        for (kinds, want) in cases {
            assert_eq!(plan(kinds), *want, "{kinds:?}");
        }
    }
}
