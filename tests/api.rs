//! End to end tests for the public API.
//!
//! These compile a snippet or a fixture, decompile it and compile the result
//! again, so that what is checked is the whole pipeline rather than one pass.
//! What the decompiler writes is then decompiled once more, and the last two
//! passes have to agree: a round trip is held to settling, which is what makes
//! the decompiler answer for its own output rather than for writing something
//! that merely compiles.

mod support;

#[test]
fn a_chunk_decompiles_to_source_that_compiles_again() {
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    let source = concat!(
        "local M = {}\n",
        "\n",
        "function M.add(a, b)\n",
        "\treturn a + b\n",
        "end\n",
        "\n",
        "function M.describe(t)\n",
        "\tlocal parts = {}\n",
        "\tfor key, value in pairs(t) do\n",
        "\t\tif type(value) == \"string\" then\n",
        "\t\t\tparts[#parts + 1] = key .. \"=\" .. value\n",
        "\t\tend\n",
        "\tend\n",
        "\treturn table.concat(parts, \", \")\n",
        "end\n",
        "\n",
        "return M\n",
    );

    let texts =
        support::round_trip(&luajit, "chunk", source, 3).expect("the chunk must round trip");
    let text = &texts[0];

    eprintln!("{text}");
    assert!(text.contains("local M = {"), "{text}");
    assert!(text.contains("add = function (a, b)"), "{text}");
    assert!(text.contains("for key, value in pairs(t) do"), "{text}");
    assert!(text.contains("if type(value) == \"string\" then"), "{text}");
    assert!(
        text.contains("parts[#parts + 1] = key .. \"=\" .. value"),
        "{text}"
    );

    assert!(
        support::settled(&texts),
        "the round trip never settled:\n{}",
        support::describe(&texts)
    );
}

/// Every fixture has to reach a fixed point under a round trip.
///
/// `a_chunk_decompiles_to_source_that_compiles_again` only proves that the
/// source written out is Lua. This compiles the written source again and
/// decompiles the result, which is what makes the decompiler answer for what it
/// wrote: losing a branch, swapping a constant or dropping a local all show up
/// as a second pass that reads something else than the first one wrote.
#[test]
fn every_fixture_round_trips() {
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    let names = support::fixture_names();
    let mut failures: Vec<String> = Vec::new();
    let mut first_pass = 0usize;

    for name in &names {
        let source = std::fs::read_to_string(support::fixture_path(name))
            .expect("the fixture should be readable");

        match support::round_trip(&luajit, name, &source, 3) {
            Ok(texts) => {
                if support::settled(&texts) {
                    // Settling on the first round trip is the common case: the
                    // compiler gives the written source back unchanged.
                    first_pass += usize::from(support::settled_after(&texts) == 1);
                } else {
                    failures.push(format!(
                        "{name}: the round trip never settled:\n{}",
                        support::describe(&texts)
                    ));
                }
            }
            Err(error) => failures.push(format!("{name}: {error}")),
        }
    }

    assert!(
        failures.is_empty(),
        "{} fixture(s) did not round trip:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
    eprintln!(
        "{first_pass} of {} fixtures settled on the first round trip",
        names.len()
    );
}

#[test]
fn the_indentation_of_the_output_can_be_chosen() {
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    let source = "local function f(a)\n\tif a then\n\t\tg()\n\tend\nend\nreturn f\n";
    let dump = support::compile_source(&luajit, "indent", source, true);

    let options = luajit_ripper::Options {
        indent: luajit_ripper::Indent::Spaces(2),
        ..Default::default()
    };
    let text = luajit_ripper::decompile(&dump, &options).expect("the snippet must decompile");
    assert!(text.contains("\n  if a then"), "{text}");
    assert!(!text.contains('\t'), "{text}");
}

#[test]
fn bit_operations_can_be_written_as_library_calls() {
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    let source = "local function f(a, b)\n\treturn a & b\nend\nreturn f\n";
    let dump = support::compile_source(&luajit, "bitop", source, true);

    let operators =
        luajit_ripper::decompile(&dump, &Default::default()).expect("the snippet must decompile");
    assert!(operators.contains("a & b"), "{operators}");

    let options = luajit_ripper::Options {
        bitop_style: luajit_ripper::BitOpStyle::BitLibrary,
        ..Default::default()
    };
    let calls = luajit_ripper::decompile(&dump, &options).expect("the snippet must decompile");
    assert!(calls.contains("bit.band(a, b)"), "{calls}");
}

#[test]
fn recovering_does_not_change_a_chunk_that_already_decompiles() {
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    // Recovery only engages where the strict mode gives up, so for input the
    // strict mode can handle the two modes have to agree exactly. Anything else
    // would mean the output depends on a flag that is only meant to be a
    // fallback.
    let sources = [
        (
            "quiet",
            "local function f(t)\n\tif t.a then\n\t\treturn 1\n\tend\n\treturn 2\nend\nreturn f\n",
        ),
        (
            "loops",
            concat!(
                "local function f(t)\n",
                "\tlocal total = 0\n",
                "\tfor i = 1, #t do\n",
                "\t\ttotal = total + t[i]\n",
                "\tend\n",
                "\tfor key, value in pairs(t) do\n",
                "\t\ttotal = total + value\n",
                "\tend\n",
                "\twhile total > 0 do\n",
                "\t\ttotal = total - 1\n",
                "\tend\n",
                "\trepeat\n",
                "\t\ttotal = total + 1\n",
                "\tuntil total > 3\n",
                "\treturn total\n",
                "end\n",
                "return f\n",
            ),
        ),
        (
            "expressions",
            concat!(
                "local function f(t)\n",
                "\tlocal mode = t.a and \"x\" or t.b and \"y\" or \"z\"\n",
                "\tif t.n == 0 or t.n > 10 then\n",
                "\t\tmode = mode .. \"!\"\n",
                "\tend\n",
                "\treturn mode\n",
                "end\n",
                "return f\n",
            ),
        ),
        (
            "short_circuits",
            concat!(
                "local function f(t)\n",
                "\tif t.a ~= nil or t.b then\n",
                "\t\treturn true\n",
                "\tend\n",
                "\tif (t.c or 0) > 0 then\n",
                "\t\treturn true\n",
                "\tend\n",
                "\tif t.d ~= nil then\n",
                "\t\treturn true\n",
                "\tend\n",
                "\treturn false\n",
                "end\n",
                "return f\n",
            ),
        ),
    ];

    for (name, source) in sources {
        let dump = support::compile_source(&luajit, name, source, true);

        let strict = luajit_ripper::decompile(&dump, &Default::default())
            .expect("the snippet must decompile");

        let options = luajit_ripper::Options {
            on_function_error: luajit_ripper::OnFunctionError::Mark,
            ..Default::default()
        };
        let recovering = luajit_ripper::decompile(&dump, &options)
            .expect("recovering must not fail where the strict mode does not");

        assert_eq!(
            strict, recovering,
            "{name}: recovering changed the output of a chunk that already decompiled"
        );
        assert!(
            !recovering.contains("Decompilation error"),
            "{name}: nothing should have been marked: {recovering}"
        );
    }
}

#[test]
fn a_captured_register_is_named_the_same_on_both_sides() {
    // A stripped dump still says which register of the parent an upvalue
    // captured. Nothing read that, so the parent wrote `slot0` and the closure
    // wrote `uv0` for the same storage: two globals once compiled again, and
    // the closure's writes went nowhere.
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    let source = "local n = 0\n\
                  local function bump()\n\
                  \tn = n + 1\n\
                  \treturn n\n\
                  end\n\
                  bump()\n\
                  bump()\n\
                  return n\n";
    let dump = support::compile_source(&luajit, "captured", source, false);
    let text = luajit_ripper::decompile(&dump, &Default::default()).expect("must decompile");

    assert!(
        !text.contains("uv"),
        "no upvalue is left unrelated to the register it captured: {text}"
    );

    // The pair has to share one name, so the closure has to write the same
    // variable the parent returns.
    let returned = text
        .lines()
        .last()
        .expect("a return statement")
        .trim()
        .to_owned();
    let name = returned
        .strip_prefix("return ")
        .expect("the last line returns a value")
        .to_owned();
    assert!(
        text.contains(&format!("{name} = {name} + 1")),
        "the closure has to update `{name}`, not a lookalike: {text}"
    );

    support::compile_source(&luajit, "captured_again", &text, false);
}

#[test]
fn a_chunk_with_debug_info_keeps_its_own_names() {
    // The recovered name must not replace one the dump already records. The
    // register this fixture captures holds another value before the closure is
    // created, so naming it for the whole function would fuse the two.
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    let source = "local n = 0\n\
                  local function bump()\n\
                  \tn = n + 1\n\
                  \treturn n\n\
                  end\n\
                  bump()\n\
                  return n\n";
    let dump = support::compile_source(&luajit, "captured_named", source, true);
    let text = luajit_ripper::decompile(&dump, &Default::default()).expect("must decompile");

    assert!(
        text.contains("local n = 0"),
        "the name from the debug information is kept: {text}"
    );
    assert!(
        !text.contains("captured"),
        "a name is not invented where the dump already has one: {text}"
    );
}

#[test]
fn a_malformed_dump_is_reported_as_an_error() {
    let error = luajit_ripper::decompile(b"not a dump", &Default::default())
        .expect_err("garbage must not decompile");
    assert!(
        matches!(error, luajit_ripper::Error::BadMagic),
        "unexpected error: {error}"
    );
}

#[test]
fn a_called_function_literal_is_wrapped_in_parentheses() {
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    // `a or function () end()` is not valid Lua: a function literal can only be
    // called when it is wrapped, as in `a or (function () end)()`. The written
    // source has to carry the parentheses, otherwise the result does not
    // compile.
    let source = concat!(
        "local function fallback()\n",
        "\treturn 1\n",
        "end\n",
        "local function pick(a)\n",
        "\treturn a or (function ()\n",
        "\t\treturn 2\n",
        "\tend)()\n",
        "end\n",
        "return pick\n",
    );
    let dump = support::compile_source(&luajit, "called_literal", source, true);
    let text =
        luajit_ripper::decompile(&dump, &Default::default()).expect("the snippet must decompile");

    assert!(
        text.contains("(function ()"),
        "the call target has to be wrapped: {text}"
    );
    assert!(
        !text.contains("or function ()"),
        "an unwrapped function literal cannot be called: {text}"
    );

    support::compile_source(&luajit, "called_literal_again", &text, false);
}

#[test]
fn a_function_that_was_given_up_on_opens_with_a_call_that_raises() {
    // The recovering mode used to leave such a function as plain code, which
    // reads as if it were faithful and returns the wrong value when run. The
    // comment that was meant to point it out never reached the output, so this
    // checks the output itself rather than any marking inside the tree.
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    // A backward goto: the branch that loops cannot be told from straight line
    // code, so the function is one the passes give up on. Goto support stays
    // off by default, so this input keeps failing.
    let source = "local n = 0\n\
                  ::again::\n\
                  n = n + 1\n\
                  if n < 3 then goto again end\n\
                  return n\n";
    let dump = support::compile_source(&luajit, "silent_loop", source, true);

    let strict = luajit_ripper::decompile(&dump, &Default::default());
    assert!(
        strict.is_err(),
        "the strict mode must not pretend it decompiled this: {strict:?}"
    );

    let options = luajit_ripper::Options {
        on_function_error: luajit_ripper::OnFunctionError::Mark,
        ..Default::default()
    };
    let text = luajit_ripper::decompile(&dump, &options).expect("recovering must not fail");

    assert!(
        text.starts_with("error(\"Decompilation incomplete\")"),
        "the function has to raise before anything else: {text}"
    );
    assert!(
        text.contains("n = n + 1"),
        "what was recovered is kept for the reader: {text}"
    );
    assert!(
        !text.contains("-- Decompilation error in this vicinity:"),
        "the comment is what did not work; the call has to carry the warning: {text}"
    );
}

#[test]
fn a_loop_without_a_conditional_exit_is_not_read_as_a_branch() {
    // The repeat-until repair looks at the instruction before the loop exit and
    // assumes it is the condition. It is not one for a loop whose body ends in
    // ordinary code, and reading its operand as a jump displacement used to
    // report "jump target is outside the function" for a perfectly valid dump.
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    let source = "local log = {}\n\
                  local i = 0\n\
                  ::top::\n\
                  i = i + 1\n\
                  if i > 3 then goto done end\n\
                  log[#log + 1] = i\n\
                  goto top\n\
                  ::done::\n\
                  return log\n";
    let dump = support::compile_source(&luajit, "no_conditional_exit", source, true);

    // Whether this dump decompiles is goto's business, not this guard's; what
    // matters here is that the loop head is no longer read as a branch and
    // reported as a jump that leaves the function.
    if let Err(error) = luajit_ripper::decompile(&dump, &Default::default()) {
        assert!(
            !error.to_string().contains("jump target is outside"),
            "the loop head has to be read correctly: {error}"
        );
    }
}

#[test]
fn an_accumulator_is_not_inlined_into_the_loop_that_writes_it() {
    // A read inside a loop runs once per iteration. Folding the value written
    // before the loop into that read computes it from the initial value every
    // time, which turns `s = s + i` into `s = 0 + i`.
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    let source = "local s = 0\n\
                  for i = 1, 3 do\n\
                  \ts = s + i\n\
                  end\n\
                  return s\n";
    let dump = support::compile_source(&luajit, "accumulator", source, false);
    let text = luajit_ripper::decompile(&dump, &Default::default()).expect("must decompile");

    assert!(
        !text.contains("= 0 +"),
        "the initial value must stay outside the loop: {text}"
    );
    assert!(
        text.contains("+ slot") || text.contains("+ "),
        "the loop still adds something to the accumulator: {text}"
    );

    // Compiling what came out and running it is the only check that the
    // meaning survived; the text alone does not say which variable is read.
    support::compile_source(&luajit, "accumulator_again", &text, false);
}

#[test]
fn a_value_read_by_a_loop_that_does_not_write_it_is_still_inlined() {
    // The guard must not cost the output its readability: a loop that only
    // reads a register has one value to read, so folding it in is right.
    let Some(luajit) = support::luajit() else {
        eprintln!("luajit not found, skipping");
        return;
    };

    let source = "local s = 5\n\
                  for i = 1, 3 do\n\
                  \tprint(s)\n\
                  end\n";
    let dump = support::compile_source(&luajit, "read_only_loop", source, false);
    let text = luajit_ripper::decompile(&dump, &Default::default()).expect("must decompile");

    assert!(
        text.contains("print(5)"),
        "a value the loop only reads is inlined as before: {text}"
    );
}
