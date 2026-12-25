<!--
#5962 slice 4: the `bounded_step_output` prompt seam (deep_seek revision 2, benchmark-only until a
paired evaluation promotes it). Evidence: in search27 batches 3 and 5 (deepseek-v4.1-flash, see
eval/bench/results/2026-10-24-search27.md) 31 of 81 and then 19 of 78
traces had a response stop on the output limit with no tool call, its whole completion spent on
reasoning. Any edit to this text changes the profile digest and fails the pinned digest test in
crates/rsid-harness/src/profile.rs: bump the profile revision with it. Revision 2 was reworded in
place by #6548 before any paid run recorded it. The text must not contradict the base bench
contract that a reply without a tool call is how a trial finishes (bench_instructions.md,
<finishing> and critical rule 6), and it must match #4028: a step stopped on the output limit is
discarded and re-requested, and only repeated stops (2 consecutive recoveries) end the attempt.
-->
<model_guidance>
Each of your responses has a bounded output budget, and your reasoning counts against it. If a response spends the whole budget on reasoning and stops at the output limit before it acts, it is discarded and the step is requested again; repeated stops like that can end your attempt.
- Keep your reasoning for each step short. End each response with the next tool call while work remains, or with your final reply (no tool call) once the task is done and checked.
- Prefer several small tool calls over one very large one: write a long file in parts, and run a long computation as a command instead of working it out in your reasoning.
- When your reasoning grows long, stop, act on what you already know and check the result.
</model_guidance>
