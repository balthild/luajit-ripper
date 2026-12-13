//! Turns a finished AST back into Lua source.
//!
//! This is a port of ljd's `lua/writer.py`. The tree is walked once to build a
//! queue of printing commands, and the queue is then turned into text. Keeping
//! the two apart means the tree walk only decides *what* is printed and the
//! second pass only decides *how*: indentation, line breaks and the blank lines
//! between statements all live in the queue processing step.
//!
//! Three things are worth knowing when reading the walk:
//!
//! * A node can be reached "too early" and marked as skipped, so that it is
//!   printed from wherever it belongs instead. The array and record lists of a
//!   table constructor are the usual case: they are printed as one list, in
//!   order, so both are skipped where they sit in the tree.
//! * The trailing `return` of a function is left out, because Lua does not need
//!   it.
//! * `t.f = function(self) end` is written as `function t:f() end` when the
//!   destination is simple enough for that.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;

use crate::ast::ext::*;
use crate::ast::nodes::*;
use crate::bytecode::{SLOT_FALSE, SLOT_TRUE};
use crate::error::{Error, Result};

// MARK: options

/// How the output is indented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Indent {
    /// One tab per level.
    #[default]
    Tabs,
    /// A number of spaces per level.
    Spaces(u8),
}

impl Indent {
    /// Appends `levels` levels of indentation to `out`.
    fn push_to(self, out: &mut String, levels: usize) {
        match self {
            Indent::Tabs => out.extend(std::iter::repeat_n('\t', levels)),
            Indent::Spaces(width) => {
                out.extend(std::iter::repeat_n(' ', levels * usize::from(width)));
            }
        }
    }
}

/// How bit operations are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BitOpStyle {
    /// The operators LuaJIT understands, like `a & b`.
    #[default]
    Operator,
    /// Calls into the `bit` library, like `bit.band(a, b)`.
    BitLibrary,
}

/// How the writer formats its output.
#[derive(Debug, Clone)]
pub struct Options {
    /// How statements are indented.
    pub indent: Indent,
    /// Whether a table constructor with one entry stays on a single line.
    pub compact_table_constructors: bool,
    /// Whether an empty block is marked with a `-- Nothing` comment.
    pub comment_empty_blocks: bool,
    /// Whether registers that were never named carry the ids of the
    /// definitions they might refer to.
    pub show_slot_ids: bool,
    /// Whether `t.f = function(self) end` is written as `function t:f() end`.
    pub function_definition_sugar: bool,
    /// Whether the `self` argument of a method is written out.
    pub write_function_definition_self_arg: bool,
    /// How bit operations are written.
    pub bitop_style: BitOpStyle,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            indent: Indent::Tabs,
            compact_table_constructors: false,
            comment_empty_blocks: true,
            show_slot_ids: false,
            function_definition_sugar: false,
            write_function_definition_self_arg: false,
            bitop_style: BitOpStyle::Operator,
        }
    }
}

// MARK: entry point

/// Renders a function definition and everything inside it.
///
/// The header of the function itself is not written: a chunk is written as the
/// statements of its main function, and a nested function is written where the
/// assignment that defines it is.
pub fn write_function(root: ArenaNode<'_>, options: &Options) -> Result<String> {
    let statements = match &*root.borrow() {
        Node::FunctionDefinition(inner) => inner.statements,
        _ => {
            return Err(Error::Internal(
                "the writer needs a function definition".to_string(),
            ));
        }
    };

    let mut writer = Writer::new(options);
    writer.visit_node(statements);

    Ok(process_queue(&writer.queue, options))
}

/// What a statement is, for the blank line rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Statement {
    None,
    Assignment,
    FunctionCall,
    Return,
    Break,
    If,
    IteratorFor,
    NumericFor,
    RepeatUntil,
    While,
    Function,
}

impl Statement {
    /// Whether the statement owns the lines it covers.
    fn is_block(self) -> bool {
        matches!(
            self,
            Statement::If
                | Statement::IteratorFor
                | Statement::NumericFor
                | Statement::RepeatUntil
                | Statement::While
                | Statement::Function
        )
    }
}

enum Command<'a> {
    StartStatement(Statement),
    EndStatement(Statement),
    EndLine,
    StartBlock,
    EndBlock,
    Write(Cow<'a, str>),
}

#[derive(Clone, Copy)]
enum TableEntry<'a> {
    ZeroIndex(ArenaNode<'a>),
    Node(ArenaNode<'a>),
}

/// The part of the writer's state that belongs to one function.
struct State<'a> {
    current_statement: Statement,
    function_name: Option<ArenaNode<'a>>,
    function_local: bool,
    function_method: bool,
}

impl<'a> State<'a> {
    fn new() -> Self {
        State {
            current_statement: Statement::None,
            function_name: None,
            function_local: false,
            function_method: false,
        }
    }
}

struct Writer<'a, 'c> {
    options: &'c Options,
    queue: Vec<Command<'a>>,
    path: Vec<ArenaNode<'a>>,
    skipped: Vec<HashSet<ArenaNode<'a>>>,
    skip_depth: usize,
    states: Vec<State<'a>>,
}

impl<'a, 'c> Writer<'a, 'c> {
    fn new(options: &'c Options) -> Self {
        Writer {
            options,
            queue: Vec::new(),
            path: Vec::new(),
            skipped: vec![HashSet::new()],
            skip_depth: 0,
            states: vec![State::new()],
        }
    }

    // MARK: queue helpers

    fn start_statement(&mut self, statement: Statement) {
        self.state().current_statement = statement;
        self.queue.push(Command::StartStatement(statement));
    }

    fn end_statement(&mut self, statement: Statement) {
        self.state().current_statement = Statement::None;
        self.queue.push(Command::EndStatement(statement));
    }

    fn end_line(&mut self) {
        self.queue.push(Command::EndLine);
    }

    fn start_block(&mut self) {
        self.queue.push(Command::StartBlock);
    }

    fn end_block(&mut self) {
        self.queue.push(Command::EndBlock);
    }

    fn write(&mut self, text: impl Into<Cow<'a, str>>) {
        self.queue.push(Command::Write(text.into()));
    }

    fn state(&mut self) -> &mut State<'a> {
        self.states
            .last_mut()
            .expect("the state stack is never empty")
    }

    /// Marks a node as printed, so it is not printed again from elsewhere.
    fn skip(&mut self, node: ArenaNode<'a>) {
        self.skipped[self.skip_depth].insert(node);
    }

    /// Writes the text of a constant that stands for a name.
    fn write_name(&mut self, key: ArenaNode<'a>) {
        if let Node::Constant(constant) = &*key.borrow()
            && let ConstantValue::String(text) = &constant.value
        {
            self.write(decode_string(text));
            return;
        }

        self.visit_node(key);
    }

    // MARK: statements

    fn visit_function_definition(&mut self, inner: &FunctionDefinition<'a>) {
        let is_statement = self.state().function_name.is_some();
        let is_method = self.state().function_method;

        if is_statement {
            self.start_statement(Statement::Function);

            if self.state().function_local {
                self.write("local ");
            }
            self.write("function ");

            let name = self.state().function_name.expect("checked by is_statement");

            if is_method && !self.options.write_function_definition_self_arg {
                let element = match &*name.borrow() {
                    Node::TableElement(element) => Some((element.table, element.key)),
                    _ => None,
                };

                match element {
                    Some((table, key)) => {
                        self.visit_node(table);
                        self.write(":");
                        self.write_name(key);
                    }
                    None => self.visit_node(name),
                }
            } else {
                self.visit_node(name);
            }

            self.write("(");
            self.state().function_name = None;
        } else {
            self.write("function (");
        }

        let args_borrowed = inner.arguments.borrow();
        let mut arguments = args_borrowed.list().map(|items| &items[..]).unwrap_or(&[]);

        // A method receives its `self` from the call, so it is not written.
        if is_method && !self.options.write_function_definition_self_arg {
            if !arguments.is_empty() {
                arguments = &arguments[1..];
            }
            self.state().function_method = false;
        }

        self.visit_comma_separated_list(arguments);
        self.write(")");
        self.end_line();

        self.visit_node(inner.statements);
        self.write("end");

        if is_statement {
            self.end_statement(Statement::Function);
        }
    }

    fn visit_table_constructor(&mut self, inner: &TableConstructor<'a>) {
        self.write("{");
        self.skip(inner.array);
        self.skip(inner.records);

        let array_borrowed = inner.array.borrow();
        let array_items = array_borrowed.list().map(|items| &items[..]).unwrap_or(&[]);
        let records_borrowed = inner.records.borrow();
        let record_items = records_borrowed
            .list()
            .map(|items| &items[..])
            .unwrap_or(&[]);

        let mut entries = Vec::with_capacity(array_items.len() + record_items.len());
        if let Some((&first, rest)) = array_items.split_first() {
            // The array part comes first, so its first entry is the first entry
            // of the combined list. Index zero is only in the array when it was
            // written explicitly; an empty placeholder stands for the value
            // that was never there.
            let value = match &*first.borrow() {
                Node::ArrayRecord(record) => record.value,
                _ => first,
            };
            if !value.is_primitive_nil() {
                entries.push(TableEntry::ZeroIndex(value));
            }
            entries.extend(rest.iter().copied().map(TableEntry::Node));
        }
        entries.extend(record_items.iter().copied().map(TableEntry::Node));

        if self.options.compact_table_constructors && entries.len() == 1 {
            self.visit_table_entry(entries[0]);
        } else if !entries.is_empty() {
            self.end_line();
            self.start_block();
            self.visit_table_entries(&entries);
            self.end_block();
        }

        self.write("}");
    }

    fn visit_table_entry(&mut self, entry: TableEntry<'a>) {
        match entry {
            TableEntry::ZeroIndex(value) => {
                self.write("[0] = ");
                self.visit_node(value);
            }
            TableEntry::Node(node) => self.visit_node(node),
        }
    }

    fn visit_table_entries(&mut self, entries: &[TableEntry<'a>]) {
        if entries.is_empty() {
            return;
        }

        for &entry in &entries[..entries.len() - 1] {
            self.visit_table_entry(entry);
            self.write(",");
            self.end_line();
        }

        self.visit_table_entry(*entries.last().expect("checked above"));
        self.end_line();
    }

    fn visit_table_record(&mut self, inner: &TableRecord<'a>) {
        if inner.key.is_valid_name() {
            self.write_name(inner.key);
            self.skip(inner.key);
            self.write(" = ");
        } else {
            self.write("[");
            self.visit_node(inner.key);
            self.write("] = ");
        }

        self.visit_node(inner.value);
    }

    fn visit_assignment(&mut self, inner: &Assignment<'a>) {
        let is_local = inner.kind == AssignmentKind::LocalDefinition;
        let dsts_borrowed = inner.destinations.borrow();
        let dsts = dsts_borrowed.list().map(|items| &items[..]).unwrap_or(&[]);
        let srcs_borrowed = inner.expressions.borrow();
        let srcs = srcs_borrowed.list().map(|items| &items[..]).unwrap_or(&[]);

        // A register that stands for a constant is not a variable, so an
        // assignment to one cannot be written out. It is left over from a
        // branch the decompiler could not make sense of; dropping it keeps the
        // output readable Lua instead of `false = ...`.
        if !dsts.is_empty() && dsts.iter().all(|node| node.is_constant_slot()) {
            return;
        }

        let mut source_is_function = false;
        if dsts.len() == 1 && srcs.len() == 1 {
            let destination = dsts[0];
            let source = srcs[0];
            source_is_function = source.is_function_definition();

            if source_is_function {
                let acceptable = if self.options.function_definition_sugar {
                    destination.is_acceptable_function_destination()
                } else {
                    destination.is_variable()
                };

                if acceptable {
                    self.state().function_name = Some(destination);
                    self.state().function_local = is_local;
                    self.state().function_method = destination.is_method(source);

                    self.visit_node(source);
                    self.skip(inner.destinations);
                    self.skip(inner.expressions);
                    return;
                }
            }
        }

        if is_local {
            self.write("local ");
        }

        let statement = if source_is_function {
            Statement::Function
        } else {
            Statement::Assignment
        };
        self.start_statement(statement);

        self.visit_node(inner.destinations);
        self.write(" = ");
        self.visit_node(inner.expressions);

        self.end_statement(statement);
    }

    // MARK: expression statements

    fn visit_binary_operator(&mut self, inner: &BinaryOperator<'a>) {
        let (kind, left, right) = (inner.kind, inner.left, inner.right);

        if self.options.bitop_style == BitOpStyle::BitLibrary
            && let Some(name) = bit_library_name(kind)
        {
            // The operands become arguments, so they never need braces.
            self.write(name);
            self.write("(");
            self.visit_node(left);
            self.write(", ");
            self.visit_node(right);
            self.write(")");
            return;
        }

        let left_precedence = precedence_of(left);
        let right_precedence = precedence_of(right);

        // A subexpression only needs braces when it binds less tightly than the
        // operator it sits under; at the same precedence it needs them on the
        // side the operator does not associate to.
        let mut left_parentheses = false;
        if let Some(precedence) = left_precedence {
            left_parentheses = if kind.is_right_associative() {
                precedence <= kind.precedence()
            } else {
                precedence < kind.precedence()
            };
        }

        let mut right_parentheses = false;
        if let Some(precedence) = right_precedence {
            right_parentheses = if kind.is_right_associative() {
                precedence < kind.precedence()
            } else {
                precedence <= kind.precedence()
            };

            // `a + (b + c)` and `a * (b * c)` are the same as `a + b + c` and
            // `a * b * c`, so the braces can go.
            if !kind.is_right_associative() && Some(kind.precedence()) == right_precedence {
                use BinaryOperatorKind::*;
                let droppable = matches!(
                    (kind, binary_kind_of(right)),
                    (Add, Some(Add | Subtract)) | (Multiply, Some(Multiply | Division))
                );
                if droppable {
                    right_parentheses = false;
                }
            }
        }

        if left_parentheses {
            self.write("(");
        }
        self.visit_node(left);
        if left_parentheses {
            self.write(")");
        }

        if kind == BinaryOperatorKind::Pow {
            // `^` is written without spaces, both here and by ljd.
            self.write("^");
        } else {
            self.write(" ");
            self.write(kind.as_str());
            self.write(" ");
        }

        if right_parentheses {
            self.write("(");
        }
        self.visit_node(right);
        if right_parentheses {
            self.write(")");
        }
    }

    fn visit_unary_operator(&mut self, inner: &UnaryOperator<'a>) {
        let (kind, operand) = (inner.kind, inner.operand);

        match kind {
            UnaryOperatorKind::Not => {
                // LuaJIT compiles the constant `false` into a register of its
                // own, so `not false` has to be written as `true`.
                if operand.is_identifier_and(|id| {
                    id.kind == IdentifierKind::Slot && id.slot == SLOT_FALSE
                }) {
                    if operand.has_error() {
                        self.end_line();
                        self.write("-- Decompilation error in this vicinity:");
                        self.end_line();
                    }
                    self.write("true");
                    return;
                }
                self.write("not ");
            }
            UnaryOperatorKind::ToString | UnaryOperatorKind::ToNumber => {
                // ljd writes these without the call, which cannot be parsed
                // back; they are written as calls here.
                let name = if kind == UnaryOperatorKind::ToString {
                    "tostring"
                } else {
                    "tonumber"
                };
                self.write(name);
                self.write("(");
                self.visit_node(operand);
                self.write(")");
                return;
            }
            UnaryOperatorKind::BitNot if self.options.bitop_style == BitOpStyle::BitLibrary => {
                self.write("bit.bnot(");
                self.visit_node(operand);
                self.write(")");
                return;
            }
            _ => self.write(kind.as_str()),
        }

        let need_parentheses = needs_parentheses_around(kind, operand);
        if need_parentheses {
            self.write("(");
        }

        // `- -x` has to keep a space, or it turns into a comment.
        if matches!(kind, UnaryOperatorKind::Minus)
            && !need_parentheses
            && operand.is_unary_operator_and(|inner| inner.kind == UnaryOperatorKind::Minus)
        {
            self.write(" ");
        }

        self.visit_node(operand);
        if need_parentheses {
            self.write(")");
        }
    }

    fn visit_function_call(&mut self, inner: &FunctionCall<'a>) {
        let (function, arguments, is_method) = (inner.function, inner.arguments, inner.is_method);

        let is_statement = self.state().current_statement == Statement::None;
        if is_statement {
            self.start_statement(Statement::FunctionCall);
        }

        if is_method {
            let (table, key) = match &*function.borrow() {
                Node::TableElement(element) => (element.table, element.key),
                _ => (function, function),
            };

            let needs_parentheses = table.neighbours_a_constructor();
            if needs_parentheses {
                self.write("(");
            }
            self.visit_node(table);
            if needs_parentheses {
                self.write(")");
            }

            self.write(":");
            self.write_name(key);
            self.skip(key);
            self.skip(function);

            self.write("(");
            self.visit_node(arguments);
            self.write(")");
            self.skip(arguments);
        } else {
            let needs_parentheses = function.neighbours_a_constructor();
            if needs_parentheses {
                self.write("(");
            }
            self.visit_node(function);
            if needs_parentheses {
                self.write(")");
            }
            self.write("(");
            self.visit_node(arguments);
            self.write(")");
        }

        if is_statement {
            self.end_statement(Statement::FunctionCall);
        }
    }

    // MARK: control flow

    fn visit_if(&mut self, inner: &If<'a>) {
        self.start_statement(Statement::If);
        self.write("if ");
        self.visit_node(inner.expression);
        self.write(" then");
        self.end_line();

        self.visit_node(inner.then_block);

        for &branch in &inner.elseifs {
            self.visit_node(branch);
        }

        let else_is_empty = inner
            .else_block
            .borrow()
            .list()
            .is_none_or(|items| items.is_empty());
        if else_is_empty {
            self.skip(inner.else_block);
        } else {
            self.write("else");
            self.end_line();
            self.visit_node(inner.else_block);
        }

        self.write("end");
        self.end_statement(Statement::If);
    }

    fn visit_elseif(&mut self, inner: &ElseIf<'a>) {
        self.write("elseif ");
        self.visit_node(inner.expression);
        self.write(" then");
        self.end_line();
        self.visit_node(inner.then_block);
    }

    fn visit_while(&mut self, inner: &While<'a>) {
        self.start_statement(Statement::While);
        self.write("while ");
        self.visit_node(inner.expression);
        self.write(" do");
        self.end_line();
        self.visit_node(inner.statements);
        self.write("end");
        self.end_statement(Statement::While);
    }

    fn visit_repeat_until(&mut self, inner: &RepeatUntil<'a>) {
        self.start_statement(Statement::RepeatUntil);
        self.write("repeat");
        self.end_line();
        self.visit_node(inner.statements);
        self.write("until ");
        self.visit_node(inner.expression);
        self.end_statement(Statement::RepeatUntil);
    }

    fn visit_numeric_for(&mut self, inner: &NumericFor<'a>) {
        // The step is left out when it is one.
        let exprs_borrowed = inner.expressions.borrow();
        let mut expressions = exprs_borrowed.list().map(|items| &items[..]).unwrap_or(&[]);
        if expressions.len() == 3
            && expressions[2]
                .is_constant_and(|constant| constant.value == ConstantValue::Integer(1))
        {
            expressions = &expressions[..2];
        }

        if expressions.is_empty() {
            self.skip(inner.expressions);
            return;
        }

        self.start_statement(Statement::NumericFor);
        self.write("for ");
        self.visit_node(inner.variable);
        self.write(" = ");
        self.skip(inner.expressions);
        self.visit_comma_separated_list(expressions);

        self.write(" do");
        self.end_line();
        self.visit_node(inner.statements);
        self.write("end");
        self.end_statement(Statement::NumericFor);
    }

    fn visit_iterator_for(&mut self, inner: &IteratorFor<'a>) {
        self.start_statement(Statement::IteratorFor);
        self.write("for ");
        self.visit_node(inner.identifiers);
        self.write(" in ");
        self.visit_node(inner.expressions);
        self.write(" do");
        self.end_line();
        self.visit_node(inner.statements);
        self.write("end");
        self.end_statement(Statement::IteratorFor);
    }

    fn visit_return(&mut self, inner: &Return<'a>) {
        self.start_statement(Statement::Return);
        let is_empty = inner
            .returns
            .borrow()
            .list()
            .is_none_or(|items| items.is_empty());
        if is_empty {
            self.write("return");
        } else {
            self.write("return ");
        }
        self.visit_node(inner.returns);
        self.end_statement(Statement::Return);
    }

    fn visit_break(&mut self) {
        self.start_statement(Statement::Break);
        self.write("break");
        self.end_statement(Statement::Break);
    }

    // MARK: lists

    fn visit_statements_list(&mut self, contents: &[ArenaNode<'a>]) {
        if self.states.len() > 1 {
            self.start_block();
        }

        // Statements inside a function get a state of their own, so that the
        // name of the function a definition belongs to is not carried over.
        self.states.push(State::new());

        if self.options.comment_empty_blocks && self.path.len() > 1 {
            let parent = self.path[self.path.len() - 2];

            let add_comment = if contents.is_empty() {
                parent.is_iterator_for() || parent.is_if() || parent.is_else_if()
            } else {
                contents.len() == 1 && contents[0].is_no_op()
            };

            if add_comment {
                self.write("-- Nothing");
                self.end_line();
            }
        }
    }

    fn leave_statements_list(&mut self) {
        self.states.pop();

        if self.states.len() > 1 {
            self.end_block();
        }
    }

    fn visit_comma_separated_list(&mut self, contents: &[ArenaNode<'a>]) {
        if contents.is_empty() {
            return;
        }

        for subnode in &contents[..contents.len() - 1] {
            self.visit_node(*subnode);
            self.write(", ");
        }

        self.visit_node(*contents.last().expect("checked above"));
    }

    fn visit_record_list(&mut self, contents: &[ArenaNode<'a>]) {
        if contents.is_empty() {
            return;
        }

        for subnode in &contents[..contents.len() - 1] {
            self.visit_node(*subnode);
            self.write(",");
            self.end_line();
        }

        self.visit_node(*contents.last().expect("checked above"));
        self.end_line();
    }

    // MARK: values

    fn visit_identifier(&mut self, identifier: &Identifier<'a>) {
        if identifier.kind == IdentifierKind::Slot {
            let slot = identifier.slot;
            if slot == SLOT_FALSE {
                self.write("false");
            } else if slot == SLOT_TRUE {
                self.write("true");
            } else {
                let mut name = format!("slot{slot}");
                if self.options.show_slot_ids {
                    let single_id = identifier.id.as_ref().map(std::slice::from_ref);
                    let ids = single_id.unwrap_or(&identifier.possible_ids[..]);

                    if !ids.is_empty() {
                        name.push('#');
                        if ids.len() == 1 {
                            let _ = write!(name, "{}", ids[0]);
                        } else {
                            name.push('{');
                            for (index, id) in ids.iter().enumerate() {
                                if index > 0 {
                                    name.push('|');
                                }
                                let _ = write!(name, "{id}");
                            }
                            name.push('}');
                        }
                    }
                }
                self.write(name);
            }
        } else if let Some(name) = identifier.name {
            self.write(name);
        } else if identifier.kind == IdentifierKind::Upvalue {
            self.write(format!("uv{}", identifier.slot));
        }
    }

    fn visit_table_element(&mut self, inner: &TableElement<'a>) {
        if inner.table.is_builtin() {
            // A global is written as its name, without the environment table.
            self.skip(inner.table);
            self.skip(inner.key);
            self.write_name(inner.key);
            return;
        }

        let needs_parentheses = inner.table.neighbours_a_constructor();
        if needs_parentheses {
            self.write("(");
        }
        self.visit_node(inner.table);
        if needs_parentheses {
            self.write(")");
        }

        if inner.key.is_valid_name() {
            self.write(".");
            self.write_name(inner.key);
            self.skip(inner.key);
        } else {
            self.write("[");
            self.visit_node(inner.key);
            self.write("]");
        }
    }

    fn visit_constant(&mut self, constant: &Constant<'a>) {
        match constant.value {
            ConstantValue::Integer(value) => self.write(value.to_string()),
            ConstantValue::Float(value) => self.write(format_number(value)),
            ConstantValue::CData(bytes) => self.write(decode_string(bytes)),
            ConstantValue::String(bytes) => self.write_string_literal(decode_string(bytes)),
        }
    }

    /// Writes a string the way ljd does: long strings for anything with more
    /// than two newlines, an escaped literal otherwise.
    ///
    /// ljd closes every long string with a bare `]]`, which the text can
    /// contain itself once the delimiter is appended (a text ending in `]`
    /// gains one). The delimiter here takes `=` signs until the text cannot
    /// close it, so the string is never cut short.
    fn write_string_literal(&mut self, text: Cow<'a, str>) {
        if text.matches('\n').count() > 2 {
            let level = long_string_level(&text);

            if level == 0 {
                self.write("[[\n");
                self.write(text);
                self.write("]]");
            } else {
                let equals = "=".repeat(level);
                self.write(format!("[{equals}[\n"));
                self.write(text);
                self.write(format!("]{equals}]"));
            }
            return;
        }

        let mut escaped = String::with_capacity(text.len() + 2);
        escaped.push('"');
        for character in text.chars() {
            match character {
                '\\' => escaped.push_str("\\\\"),
                '\t' => escaped.push_str("\\t"),
                '\n' => escaped.push_str("\\n"),
                '\r' => escaped.push_str("\\r"),
                '"' => escaped.push_str("\\\""),
                // ljd only handles the escapes above; anything else that
                // cannot sit in a literal is written as a numeric escape so
                // that the text can be read back.
                character if character.is_control() => {
                    let mut buf = [0u8; 4];
                    for &byte in character.encode_utf8(&mut buf).as_bytes() {
                        let _ = write!(escaped, "\\{byte}");
                    }
                }
                character => escaped.push(character),
            }
        }
        escaped.push('"');
        self.write(escaped);
    }

    fn visit_primitive(&mut self, inner: &Primitive) {
        let text = match inner.kind {
            PrimitiveKind::False => "false",
            PrimitiveKind::True => "true",
            PrimitiveKind::Nil => "nil",
        };
        self.write(text);
    }

    // MARK: walk

    /// Prints a node and its children.
    fn visit_node(&mut self, node: ArenaNode<'a>) {
        if self.skipped[self.skip_depth].contains(&node) {
            // A `nil` right after a comma is an empty slot in an argument
            // list, and those are written out.
            let after_comma =
                matches!(self.queue.last(), Some(Command::Write(text)) if text == ", ");
            if !(node.is_primitive_nil() && after_comma) {
                return;
            }
        }

        self.skip(node);
        self.skip_depth += 1;
        if self.skip_depth == self.skipped.len() {
            self.skipped.push(HashSet::new());
        }
        self.path.push(node);

        // A node a pass gave up on is pointed out, so that the code around it
        // is not mistaken for a faithful rendering.
        if node.has_error() {
            self.end_line();
            self.write("-- Decompilation error in this vicinity:");
            self.end_line();
        }

        self.dispatch(node);

        self.path.pop();
        self.skipped[self.skip_depth].clear();
        self.skip_depth -= 1;
    }

    fn dispatch(&mut self, node: ArenaNode<'a>) {
        let borrowed = node.borrow();
        match &*borrowed {
            Node::FunctionDefinition(inner) => self.visit_function_definition(inner),
            Node::TableConstructor(inner) => self.visit_table_constructor(inner),
            Node::TableRecord(inner) => self.visit_table_record(inner),
            Node::Assignment(inner) => self.visit_assignment(inner),
            Node::BinaryOperator(inner) => self.visit_binary_operator(inner),
            Node::UnaryOperator(inner) => self.visit_unary_operator(inner),
            Node::FunctionCall(inner) => self.visit_function_call(inner),
            Node::If(inner) => self.visit_if(inner),
            Node::ElseIf(inner) => self.visit_elseif(inner),
            Node::While(inner) => self.visit_while(inner),
            Node::RepeatUntil(inner) => self.visit_repeat_until(inner),
            Node::NumericFor(inner) => self.visit_numeric_for(inner),
            Node::IteratorFor(inner) => self.visit_iterator_for(inner),
            Node::Return(inner) => self.visit_return(inner),
            Node::Break => self.visit_break(),
            Node::Statements(items) => {
                // A nested function ends with an implicit `return`; it is not
                // written out.
                let mut slice = &items[..];
                if self.path.len() > 1
                    && self.path[self.path.len() - 2].is_function_definition()
                    && slice.len() > 1
                    && slice.last().is_return_and(|inner| {
                        inner.returns.borrow().list().is_none_or(|r| r.is_empty())
                    })
                {
                    slice = &slice[..slice.len() - 1];
                }
                self.visit_statements_list(slice);
                for &child in slice {
                    self.visit_node(child);
                }
                self.leave_statements_list();
            }
            Node::Identifiers(items) | Node::Variables(items) | Node::Expressions(items) => {
                self.visit_comma_separated_list(&items[..]);
            }
            Node::Records(items) => self.visit_record_list(&items[..]),
            Node::Identifier(inner) => self.visit_identifier(inner),
            Node::TableElement(inner) => self.visit_table_element(inner),
            Node::Constant(inner) => self.visit_constant(inner),
            Node::Primitive(inner) => self.visit_primitive(inner),
            Node::ArrayRecord(inner) => self.visit_node(inner.value),
            Node::Vararg => self.write("..."),
            Node::MulTres => self.write("MULTRES"),
            Node::NoOp(_) => {}
            _ => {
                for child in borrowed.children() {
                    self.visit_node(child);
                }
            }
        }
    }
}

// MARK: operators

/// The `bit` library function for an operator, when there is one.
fn bit_library_name(kind: BinaryOperatorKind) -> Option<&'static str> {
    use BinaryOperatorKind::*;
    match kind {
        BitOr => Some("bit.bor"),
        BitXor => Some("bit.bxor"),
        BitAnd => Some("bit.band"),
        ShiftLeft => Some("bit.lshift"),
        ShiftRight => Some("bit.rshift"),
        ShiftArithmeticRight => Some("bit.arshift"),
        _ => None,
    }
}

/// How tightly a node binds, when it is an operator.
fn precedence_of(node: ArenaNode<'_>) -> Option<Precedence> {
    match &*node.borrow() {
        Node::BinaryOperator(inner) => Some(inner.kind.precedence()),
        Node::UnaryOperator(_) => Some(Precedence::Unary),
        _ => None,
    }
}

/// Whether an operand has to be wrapped in braces.
///
/// Every binary operator binds less tightly than a unary one, so it always
/// needs them; between two unary operators it depends on which one comes first.
fn needs_parentheses_around(kind: UnaryOperatorKind, operand: ArenaNode<'_>) -> bool {
    match &*operand.borrow() {
        Node::BinaryOperator(_) => true,
        Node::UnaryOperator(inner) => inner.kind.rank() < kind.rank(),
        _ => false,
    }
}

/// The operator of a binary operator node.
fn binary_kind_of(node: ArenaNode<'_>) -> Option<BinaryOperatorKind> {
    match &*node.borrow() {
        Node::BinaryOperator(inner) => Some(inner.kind),
        _ => None,
    }
}

// MARK: node predicates

/// Questions the writer asks of a node that come from how Lua source is
/// written rather than from the shape of the graph.
///
/// They live with the writer rather than with the node model because they lean
/// on the writer's own idea of what can be written: [`decode_string`] to read a
/// key, [`RESERVED_WORDS`] and [`is_valid_identifier`] to decide a name. The
/// bound is [`AsNode`], so the same question can be asked of a [`ArenaNode`], of
/// an `Option` of one, or of a node itself.
trait WriterNodeExt<'a>: AsNode<'a> + Sized {
    /// Whether this is a register that stands for one of the constants `false`
    /// and `true`.
    fn is_constant_slot(&self) -> bool {
        self.is_identifier_and(|identifier| {
            identifier.kind == IdentifierKind::Slot
                && (identifier.slot == SLOT_FALSE || identifier.slot == SLOT_TRUE)
        })
    }

    /// Whether a value has to be wrapped before it can be indexed or called.
    fn neighbours_a_constructor(&self) -> bool {
        self.is_table_constructor()
            || self.is_binary_operator()
            || self.is_unary_operator()
            || self.is_function_definition()
            || self.is_constant_string()
    }

    /// Whether a destination can be written as the name of a function.
    fn is_variable(&self) -> bool {
        self.is_identifier() || self.is_global()
    }

    /// Whether the node reads a global through the function environment.
    fn is_global(&self) -> bool {
        self.is_table_element_and(|inner| inner.table.is_builtin())
    }

    /// Whether the node is the `_env` builtin global access goes through.
    fn is_builtin(&self) -> bool {
        self.is_identifier_and(|identifier| identifier.kind == IdentifierKind::Builtin)
    }

    /// Whether the destination can carry a `function name()` prefix.
    ///
    /// A plain name always can; an index expression can when every key on the
    /// way down is a string that reads as an identifier, so that
    /// `t.a.b` can be written as a name but `t["not a name"]` cannot.
    fn is_acceptable_function_destination(&self) -> bool {
        let Some(node) = self.as_node() else {
            return false;
        };
        match &*node {
            Node::Identifier(_) => true,
            Node::TableElement(element) => {
                element.key.is_valid_name() && element.table.is_acceptable_function_destination()
            }
            _ => false,
        }
    }

    /// Whether a key can be written as a name.
    fn is_valid_name(&self) -> bool {
        self.is_constant_and(|constant| {
            let ConstantValue::String(name) = &constant.value else {
                return false;
            };
            let name = decode_string(name);

            is_valid_identifier(&name) && !RESERVED_WORDS.contains(&name.as_ref())
        })
    }

    /// Whether `function`'s first argument is the `self` a method takes, which
    /// is what lets the definition be written with a `:`.
    fn is_method(&self, function: impl AsNode<'a>) -> bool {
        let Some(node) = self.as_node() else {
            return false;
        };
        let Some(function) = function.as_node() else {
            return false;
        };

        let arguments = match &*function {
            Node::FunctionDefinition(inner) => inner.arguments,
            _ => return false,
        };
        let Some(first) = arguments.list_first() else {
            return false;
        };
        if !first.is_identifier_and(|identifier| identifier.name == Some("self")) {
            return false;
        }

        node.is_table_element()
    }
}
impl<'a, T: AsNode<'a>> WriterNodeExt<'a> for T {}

// MARK: names

/// Whether a string can be written as a Lua name.
fn is_valid_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_alphabetic() || first == b'_' => {}
        _ => return false,
    }

    bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

const RESERVED_WORDS: [&str; 21] = [
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "if", "in", "local",
    "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

// MARK: value formatting

/// Reads the bytes of a string constant as text.
///
/// Constants are raw bytes. Whatever is valid UTF-8 is kept as it is, and every
/// byte that is not is written as a `\xNN` escape, which is what Python's
/// `backslashreplace` does. Keeping the valid parts matters: a newline after an
/// invalid byte is still a newline, and decides how the string is written.
fn decode_string(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;

    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                out.push_str(text);
                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                // `error_len` is `None` when the input simply ends in the
                // middle of a sequence.
                let invalid = error.error_len().unwrap_or(rest.len() - valid);

                out.push_str(std::str::from_utf8(&rest[..valid]).expect("checked by the error"));
                for byte in &rest[valid..valid + invalid] {
                    let _ = write!(out, "\\x{byte:02x}");
                }
                rest = &rest[valid + invalid..];
            }
        }
    }

    Cow::Owned(out)
}

/// The number of `=` signs a long string needs so that only its own closing
/// delimiter can end it.
///
/// A long string opened as `[` + `=` * n + `[` ends at the first
/// `]` + `=` * n + `]` after it. That occurrence can also be built out of a
/// trailing `]` of the text and the closing delimiter that follows it, which is
/// why a trailing `]` + `=` * n prefix of the closing delimiter must also be
/// rejected. The smallest level whose only occurrence is the closing delimiter
/// is the one to use.
fn long_string_level(text: &str) -> usize {
    let mut level = 0;
    loop {
        let closing = format!("]{}]", "=".repeat(level));
        let trailing = &closing[..level + 1];
        if !text.ends_with(trailing) && !text.contains(&closing) {
            return level;
        }
        level += 1;
    }
}

/// Formats a number so that Lua reads back the same value.
///
/// The result matches what Python's `repr` produces for the same double, which
/// is what ljd writes: the shortest form that round trips, in ordinary notation
/// unless the exponent is very small or very large.
fn format_number(value: f64) -> String {
    if value.is_nan() {
        return "(0/0)".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "math.huge".to_string()
        } else {
            "-math.huge".to_string()
        };
    }

    let sign = if value.is_sign_negative() { "-" } else { "" };
    let value = value.abs();

    // `{:e}` gives the shortest digits that round trip, as `d.ddde<exp>`.
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("the scientific form always has an exponent");
    let exponent: i32 = exponent.parse().expect("the exponent is a number");

    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };

    // The exponent of the leading digit; a value is written in ordinary
    // notation while that is at least -4 and below 16.
    let leading = exponent + mantissa.chars().take_while(|c| *c != '.').count() as i32 - 1;

    if !(-4..16).contains(&leading) {
        let fraction = digits.get(1..).unwrap_or("");
        let mantissa = if fraction.is_empty() {
            digits.to_string()
        } else {
            format!("{}.{fraction}", &digits[..1])
        };
        let sign_of_exponent = if leading < 0 { '-' } else { '+' };
        return format!("{sign}{mantissa}e{sign_of_exponent}{:02}", leading.abs());
    }

    let mut text = sign.to_string();
    if leading >= 0 {
        let whole = (leading + 1) as usize;
        if digits.len() > whole {
            text.push_str(&digits[..whole]);
            text.push('.');
            text.push_str(&digits[whole..]);
        } else {
            text.push_str(digits);
            text.extend(std::iter::repeat_n('0', whole - digits.len()));
            text.push_str(".0");
        }
    } else {
        text.push_str("0.");
        text.extend(std::iter::repeat_n('0', (-leading - 1) as usize));
        text.push_str(digits);
    }

    text
}

// MARK: queue rendering

/// The next command that is neither a line break nor text.
fn next_significant<'a>(queue: &'a [Command<'a>], index: usize) -> Option<&'a Command<'a>> {
    let mut i = index + 1;

    while i < queue.len() {
        if !matches!(queue[i], Command::EndLine | Command::Write(_)) {
            return Some(&queue[i]);
        }
        i += 1;
    }

    None
}

/// Turns the commands into the text they stand for.
fn process_queue(queue: &[Command<'_>], options: &Options) -> String {
    let mut out = String::new();
    let mut indent = 0usize;
    let mut line_broken = true;

    for (index, command) in queue.iter().enumerate() {
        match command {
            Command::StartStatement(_) => {}
            Command::EndStatement(statement) => {
                out.push('\n');
                line_broken = true;

                // Statements of different kinds are separated by a blank line,
                // and a block statement always gets one around it.
                if let Some(Command::StartStatement(next)) = next_significant(queue, index)
                    && (next != statement || statement.is_block() || next.is_block())
                {
                    out.push('\n');
                }
            }
            Command::EndLine => {
                out.push('\n');
                line_broken = true;
            }
            Command::StartBlock => indent += 1,
            Command::EndBlock => indent = indent.saturating_sub(1),
            Command::Write(text) => {
                if line_broken {
                    options.indent.push_to(&mut out, indent);
                    line_broken = false;
                }
                out.push_str(text);
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use oxc_allocator::{Allocator, ArenaVec};

    use super::*;

    #[test]
    fn writing_the_same_ast_twice_produces_identical_output() {
        let arena = Allocator::default();
        let alloc = &arena;

        // Nested function ending with an empty `return` (must not mutate the
        // nested statement list).
        let empty_return = ArenaNode::new_return(
            alloc,
            Return {
                returns: ArenaNode::new_expressions(alloc, Vec::new()),
                meta: Meta::default(),
            },
        );
        let one = ArenaNode::new_constant(
            alloc,
            Constant {
                value: ConstantValue::Integer(1),
                meta: Meta::default(),
            },
        );
        let ret_one = ArenaNode::new_return(
            alloc,
            Return {
                returns: ArenaNode::new_expressions(alloc, [one]),
                meta: Meta::default(),
            },
        );
        let nested_fn = ArenaNode::new_function_definition(
            alloc,
            FunctionDefinition {
                arguments: ArenaNode::new_identifiers(alloc, Vec::new()),
                statements: ArenaNode::new_statements(alloc, [ret_one, empty_return]),
                upvalues: ArenaVec::new_in(&alloc),
                debug: alloc.alloc(crate::bytecode::DebugInfo::new_in(alloc)),
                instruction_count: 0,
                meta: Meta::default(),
            },
        );
        let fn_var = ArenaNode::new_identifier(
            alloc,
            Identifier::new(alloc, IdentifierKind::Local, 0, Meta::default()),
        );
        if let Node::Identifier(inner) = &mut *fn_var.borrow_mut() {
            inner.name = Some("f");
        }
        let fn_assign = ArenaNode::new_assignment(
            alloc,
            Assignment {
                expressions: ArenaNode::new_expressions(alloc, [nested_fn]),
                destinations: ArenaNode::new_variables(alloc, [fn_var]),
                kind: AssignmentKind::LocalDefinition,
                meta: Meta::default(),
            },
        );

        // Table constructor with a non-nil index-0 array record (must not
        // allocate throwaway nodes or mutate the AST).
        let zero_val = ArenaNode::new_constant(
            alloc,
            Constant {
                value: ConstantValue::Integer(42),
                meta: Meta::default(),
            },
        );
        let array_rec = ArenaNode::new_array_record(
            alloc,
            ArrayRecord {
                value: zero_val,
                meta: Meta::default(),
            },
        );
        let table = ArenaNode::new_table_constructor(
            alloc,
            TableConstructor {
                array: ArenaNode::new_records(alloc, [array_rec]),
                records: ArenaNode::new_records(alloc, Vec::new()),
                meta: Meta::default(),
            },
        );
        let tbl_var = ArenaNode::new_identifier(
            alloc,
            Identifier::new(alloc, IdentifierKind::Local, 1, Meta::default()),
        );
        if let Node::Identifier(inner) = &mut *tbl_var.borrow_mut() {
            inner.name = Some("t");
        }
        let tbl_assign = ArenaNode::new_assignment(
            alloc,
            Assignment {
                expressions: ArenaNode::new_expressions(alloc, [table]),
                destinations: ArenaNode::new_variables(alloc, [tbl_var]),
                kind: AssignmentKind::LocalDefinition,
                meta: Meta::default(),
            },
        );

        // `not SLOT_FALSE` (must not mutate `identifier.slot` to `SLOT_TRUE`).
        let false_slot = ArenaNode::new_identifier(
            alloc,
            Identifier::new(alloc, IdentifierKind::Slot, SLOT_FALSE, Meta::default()),
        );
        let not_false = ArenaNode::new_unary(
            alloc,
            UnaryOperator {
                kind: UnaryOperatorKind::Not,
                operand: false_slot,
                meta: Meta::default(),
            },
        );
        let flag_var = ArenaNode::new_identifier(
            alloc,
            Identifier::new(alloc, IdentifierKind::Local, 2, Meta::default()),
        );
        if let Node::Identifier(inner) = &mut *flag_var.borrow_mut() {
            inner.name = Some("b");
        }
        let bool_assign = ArenaNode::new_assignment(
            alloc,
            Assignment {
                expressions: ArenaNode::new_expressions(alloc, [not_false]),
                destinations: ArenaNode::new_variables(alloc, [flag_var]),
                kind: AssignmentKind::LocalDefinition,
                meta: Meta::default(),
            },
        );

        let root = ArenaNode::new_function_definition(
            alloc,
            FunctionDefinition {
                arguments: ArenaNode::new_identifiers(alloc, Vec::new()),
                statements: ArenaNode::new_statements(alloc, [fn_assign, tbl_assign, bool_assign]),
                upvalues: ArenaVec::new_in(&alloc),
                debug: alloc.alloc(crate::bytecode::DebugInfo::new_in(alloc)),
                instruction_count: 0,
                meta: Meta::default(),
            },
        );

        let options = Options::default();
        let first = write_function(root, &options).expect("first render");
        let second = write_function(root, &options).expect("second render");
        assert_eq!(first, second);
        assert!(first.contains("local b = true"));
        assert!(first.contains("[0] = 42"));
    }

    #[test]
    fn long_string_level_avoids_inner_and_trailing_delimiters() {
        assert_eq!(long_string_level("hello\nworld\nfoo\nbar"), 0);
        assert_eq!(long_string_level("ends with ]"), 1);
        assert_eq!(long_string_level("contains ]] inside"), 1);
        assert_eq!(long_string_level("ends with ]="), 0);
        assert_eq!(long_string_level("a]=] and ]"), 2);
        assert_eq!(long_string_level("contains ]], ]=] and ends with ]=="), 3);
    }

    fn named_local<'a>(alloc: &'a Allocator, name: &'a str, slot: u32) -> ArenaNode<'a> {
        let node = ArenaNode::new_identifier(
            alloc,
            Identifier::new(alloc, IdentifierKind::Local, slot, Meta::default()),
        );
        if let Node::Identifier(inner) = &mut *node.borrow_mut() {
            inner.name = Some(name);
        }
        node
    }

    fn string_const<'a>(alloc: &'a Allocator, text: &[u8]) -> ArenaNode<'a> {
        ArenaNode::new_constant(
            alloc,
            Constant {
                value: ConstantValue::String(alloc.alloc_slice_copy(text)),
                meta: Meta::default(),
            },
        )
    }

    fn simple_assignment<'a>(alloc: &'a Allocator, name: &'a str, val: i32) -> ArenaNode<'a> {
        let dst = named_local(alloc, name, 0);
        let src = ArenaNode::new_constant(
            alloc,
            Constant {
                value: ConstantValue::Integer(val),
                meta: Meta::default(),
            },
        );
        ArenaNode::new_assignment(
            alloc,
            Assignment {
                expressions: ArenaNode::new_expressions(alloc, [src]),
                destinations: ArenaNode::new_variables(alloc, [dst]),
                kind: AssignmentKind::Normal,
                meta: Meta::default(),
            },
        )
    }

    #[test]
    fn indent_spaces_honors_arbitrary_widths() {
        let arena = Allocator::default();
        let alloc = &arena;

        let body_stmt = simple_assignment(alloc, "x", 1);
        let while_node = ArenaNode::new_while(
            alloc,
            While {
                expression: ArenaNode::new_primitive(alloc, PrimitiveKind::True),
                statements: ArenaNode::new_statements(alloc, [body_stmt]),
                meta: Meta::default(),
            },
        );
        let root = ArenaNode::new_function_definition(
            alloc,
            FunctionDefinition {
                arguments: ArenaNode::new_identifiers(alloc, Vec::new()),
                statements: ArenaNode::new_statements(alloc, [while_node]),
                upvalues: ArenaVec::new_in(&alloc),
                debug: alloc.alloc(crate::bytecode::DebugInfo::new_in(alloc)),
                instruction_count: 0,
                meta: Meta::default(),
            },
        );

        let check = |indent: Indent, expected_line: &str| {
            let options = Options {
                indent,
                ..Default::default()
            };
            let rendered = write_function(root, &options).expect("render");
            assert_eq!(rendered, format!("while true do\n{expected_line}\nend\n"));
        };

        check(Indent::Spaces(0), "x = 1");
        check(Indent::Spaces(2), "  x = 1");
        check(Indent::Spaces(5), "     x = 1");
        check(Indent::Spaces(6), "      x = 1");
        check(Indent::Tabs, "\tx = 1");
    }

    #[test]
    fn numeric_for_with_empty_expressions_does_not_corrupt_following_statements() {
        let arena = Allocator::default();
        let alloc = &arena;

        let empty_for = ArenaNode::new_numeric_for(
            alloc,
            NumericFor {
                variable: named_local(alloc, "i", 0),
                expressions: ArenaNode::new_expressions(alloc, Vec::new()),
                statements: ArenaNode::new_statements(alloc, Vec::new()),
                meta: Meta::default(),
            },
        );
        let after = simple_assignment(alloc, "a", 1);
        let root = ArenaNode::new_function_definition(
            alloc,
            FunctionDefinition {
                arguments: ArenaNode::new_identifiers(alloc, Vec::new()),
                statements: ArenaNode::new_statements(alloc, [empty_for, after]),
                upvalues: ArenaVec::new_in(&alloc),
                debug: alloc.alloc(crate::bytecode::DebugInfo::new_in(alloc)),
                instruction_count: 0,
                meta: Meta::default(),
            },
        );

        let rendered = write_function(root, &Options::default()).expect("render");
        assert_eq!(rendered, "a = 1\n");
    }

    #[test]
    fn function_definition_sugar_rejects_reserved_word_and_non_ascii_keys() {
        let arena = Allocator::default();
        let alloc = &arena;

        let make_sugar_assign = |key_bytes: &[u8]| {
            let table = named_local(alloc, "t", 0);
            let key = string_const(alloc, key_bytes);
            let dst = ArenaNode::new_table_element(
                alloc,
                TableElement {
                    table,
                    key,
                    meta: Meta::default(),
                },
            );
            let func = ArenaNode::new_function_definition(
                alloc,
                FunctionDefinition {
                    arguments: ArenaNode::new_identifiers(alloc, Vec::new()),
                    statements: ArenaNode::new_statements(alloc, Vec::new()),
                    upvalues: ArenaVec::new_in(&alloc),
                    debug: alloc.alloc(crate::bytecode::DebugInfo::new_in(alloc)),
                    instruction_count: 0,
                    meta: Meta::default(),
                },
            );
            ArenaNode::new_assignment(
                alloc,
                Assignment {
                    expressions: ArenaNode::new_expressions(alloc, [func]),
                    destinations: ArenaNode::new_variables(alloc, [dst]),
                    kind: AssignmentKind::Normal,
                    meta: Meta::default(),
                },
            )
        };

        let reserved_assign = make_sugar_assign(b"end");
        let non_ascii_assign = make_sugar_assign("变量".as_bytes());
        let valid_assign = make_sugar_assign(b"ok_1");

        let root = ArenaNode::new_function_definition(
            alloc,
            FunctionDefinition {
                arguments: ArenaNode::new_identifiers(alloc, Vec::new()),
                statements: ArenaNode::new_statements(
                    alloc,
                    [reserved_assign, non_ascii_assign, valid_assign],
                ),
                upvalues: ArenaVec::new_in(&alloc),
                debug: alloc.alloc(crate::bytecode::DebugInfo::new_in(alloc)),
                instruction_count: 0,
                meta: Meta::default(),
            },
        );

        let options = Options {
            function_definition_sugar: true,
            ..Default::default()
        };
        let rendered = write_function(root, &options).expect("render");
        assert!(rendered.contains("t[\"end\"] = function ()"), "{rendered}");
        assert!(rendered.contains("t[\"变量\"] = function ()"), "{rendered}");
        assert!(rendered.contains("function t.ok_1()"), "{rendered}");
    }

    #[test]
    fn table_keys_require_ascii_identifiers() {
        assert!(is_valid_identifier("foo_1"));
        assert!(is_valid_identifier("_bar"));
        assert!(!is_valid_identifier(""));
        assert!(!is_valid_identifier("1abc"));
        assert!(!is_valid_identifier("变量"));
        assert!(!is_valid_identifier("café"));

        let arena = Allocator::default();
        let alloc = &arena;
        let record_for = |key_bytes: &[u8]| {
            ArenaNode::new_table_record(
                alloc,
                TableRecord {
                    key: string_const(alloc, key_bytes),
                    value: ArenaNode::new_constant(
                        alloc,
                        Constant {
                            value: ConstantValue::Integer(1),
                            meta: Meta::default(),
                        },
                    ),
                    meta: Meta::default(),
                },
            )
        };

        let table = ArenaNode::new_table_constructor(
            alloc,
            TableConstructor {
                array: ArenaNode::new_records(alloc, Vec::new()),
                records: ArenaNode::new_records(
                    alloc,
                    [
                        record_for(b"ok"),
                        record_for(b"end"),
                        record_for(b"1x"),
                        record_for("键".as_bytes()),
                    ],
                ),
                meta: Meta::default(),
            },
        );
        let dst = named_local(alloc, "t", 0);
        let assign = ArenaNode::new_assignment(
            alloc,
            Assignment {
                expressions: ArenaNode::new_expressions(alloc, [table]),
                destinations: ArenaNode::new_variables(alloc, [dst]),
                kind: AssignmentKind::LocalDefinition,
                meta: Meta::default(),
            },
        );
        let root = ArenaNode::new_function_definition(
            alloc,
            FunctionDefinition {
                arguments: ArenaNode::new_identifiers(alloc, Vec::new()),
                statements: ArenaNode::new_statements(alloc, [assign]),
                upvalues: ArenaVec::new_in(&alloc),
                debug: alloc.alloc(crate::bytecode::DebugInfo::new_in(alloc)),
                instruction_count: 0,
                meta: Meta::default(),
            },
        );

        let rendered = write_function(root, &Options::default()).expect("render");
        assert!(rendered.contains("ok = 1"), "{rendered}");
        assert!(rendered.contains("[\"end\"] = 1"), "{rendered}");
        assert!(rendered.contains("[\"1x\"] = 1"), "{rendered}");
        assert!(rendered.contains("[\"键\"] = 1"), "{rendered}");
    }

    #[test]
    fn new_error_call_uses_expressions_for_arguments() {
        let arena = Allocator::default();
        let alloc = &arena;
        let call = crate::ast::helpers::new_error_call(alloc, crate::ast::helpers::FAILED_MESSAGE);

        match &*call.borrow() {
            Node::FunctionCall(inner) => assert!(inner.arguments.is_expressions()),
            other => panic!("expected call node, got {}", other.kind()),
        }

        let root = ArenaNode::new_function_definition(
            alloc,
            FunctionDefinition {
                arguments: ArenaNode::new_identifiers(alloc, Vec::new()),
                statements: ArenaNode::new_statements(alloc, [call]),
                upvalues: ArenaVec::new_in(&alloc),
                debug: alloc.alloc(crate::bytecode::DebugInfo::new_in(alloc)),
                instruction_count: 0,
                meta: Meta::default(),
            },
        );
        let rendered = write_function(root, &Options::default()).expect("render");
        assert_eq!(rendered, "error(\"Decompilation failed\")\n");
    }
}
