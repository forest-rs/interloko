//! Indexed, borrowed records from a classic format-4 textdump. The host
//! handles counted repetitions and frames each program before parsing it.

use super::{Grammar, Verb, compose};
use arbeto::{Parse, Parser, Span};

#[derive(Debug, PartialEq)]
enum Value<'s> {
    Record,
    Integer(i64),
    Object(i64),
    String(&'s str),
    Error(u8),
    List(usize),
    Clear,
    Unset,
    Float(f64),
}

// Preorder indices. The next sibling starts immediately after the subtree.
// A list or object can be traversed without recursion or per-record vectors.
struct Field<'s> {
    name: &'static str,
    value: Value<'s>,
    span: Span,
    next: usize,
}

#[derive(Default)]
pub(super) struct Catalog<'s>(Vec<Field<'s>>);

impl Catalog<'_> {
    pub fn print(&self) {
        for (id, field) in self.0.iter().enumerate() {
            println!(
                "{id}..{} {}..{} {} {:?}",
                field.next, field.span.start, field.span.end, field.name, field.value
            );
        }
    }
}

struct Reader<'g, 's> {
    parser: Parser<'g, 'static>,
    file: &'s str,
    pos: usize,
    catalog: Catalog<'s>,
}

impl<'g, 's> Reader<'g, 's> {
    fn new(file: &'s str, grammar: &'g Grammar<'static>) -> Self {
        Self {
            parser: grammar.parser(),
            file,
            pos: 0,
            catalog: Catalog::default(),
        }
    }

    fn line(&mut self) -> Result<&'s str, String> {
        let (line, _) = self.file[self.pos..]
            .split_once('\n')
            .ok_or_else(|| format!("missing line at byte {}", self.pos))?;
        self.pos += line.len() + 1;
        Ok(line.strip_suffix('\r').unwrap_or(line))
    }

    fn push(&mut self, start: usize, name: &'static str, value: Value<'s>) -> usize {
        let id = self.catalog.0.len();
        self.catalog.0.push(Field {
            name,
            value,
            span: Span::new(start, self.pos),
            next: id + 1,
        });
        id
    }

    fn close(&mut self, id: usize) {
        self.catalog.0[id].next = self.catalog.0.len();
        self.catalog.0[id].span.end = self.pos;
    }

    fn record(&mut self, name: &'static str) -> usize {
        self.push(self.pos, name, Value::Record)
    }

    fn count(&mut self, name: &'static str, suffix: &str) -> Result<usize, String> {
        let start = self.pos;
        let n = self
            .line()?
            .strip_suffix(suffix)
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n <= self.file.len())
            .ok_or_else(|| format!("invalid {name} count at byte {start}"))?;
        self.push(start, name, Value::Integer(n as i64));
        Ok(n)
    }

    fn parse(&mut self, rule: &'static str, start: usize) -> Result<Parse<'static, 's>, String> {
        self.parser
            .parse(rule, &self.file[start..self.pos], start)
            .map_err(|e| format!("invalid {rule} at byte {}", e.span.start))
    }

    fn fields(&mut self, rule: &'static str, lines: usize) -> Result<(), String> {
        let start = self.pos;
        for _ in 0..lines {
            self.line()?;
        }
        let tree = self.parse(rule, start)?;
        let record = tree.root().find_rule(rule).expect("record rule");
        for child in record.named_children() {
            let name = child.element().binding_name.expect("record field label");
            let text = child.text().trim_end_matches(['\r', '\n']);
            let value = if child.is_rule("string-line") {
                Value::String(text)
            } else {
                let n = text
                    .parse()
                    .map_err(|_| format!("invalid {name} at byte {}", child.span().start))?;
                if child.is_rule("ref-line") {
                    Value::Object(n)
                } else {
                    Value::Integer(n)
                }
            };
            let id = self.push(child.span().start, name, value);
            self.catalog.0[id].span = child.span();
        }
        Ok(())
    }

    fn string(&mut self, name: &'static str) -> Result<(), String> {
        let start = self.pos;
        let text = self.line()?;
        self.push(start, name, Value::String(text));
        Ok(())
    }

    fn value(&mut self) -> Result<(), String> {
        let mut lists = Vec::new();
        loop {
            let start = self.pos;
            let tag = self.line()?;
            let text = if matches!(tag, "5" | "6") {
                ""
            } else {
                self.line()?
            };
            let tree = self.parse("value-head", start)?;
            let node = tree.root().find_rule("value-head").expect("value rule");
            let invalid = || format!("out-of-range value at byte {start}");
            let value = match node.element().alternative_name {
                Some("integer") => Value::Integer(text.parse().map_err(|_| invalid())?),
                Some("object") => Value::Object(text.parse().map_err(|_| invalid())?),
                Some("string") => Value::String(text),
                Some("error") => {
                    Value::Error(text.parse().ok().filter(|&n| n < 16).ok_or_else(invalid)?)
                }
                Some("float") => Value::Float(
                    text.parse::<f64>()
                        .ok()
                        .filter(|n| n.is_finite())
                        .ok_or_else(invalid)?,
                ),
                Some("clear") => Value::Clear,
                Some("unset") => Value::Unset,
                Some("list") => Value::List(text.parse().map_err(|_| invalid())?),
                _ => unreachable!("value grammar"),
            };
            let id = self.push(start, "value", value);
            if let Value::List(n @ 1..) = self.catalog.0[id].value {
                lists.push((id, n));
                continue;
            }
            loop {
                let Some((parent, remaining)) = lists.last_mut() else {
                    return Ok(());
                };
                *remaining -= 1;
                if *remaining > 0 {
                    break;
                }
                self.close(*parent);
                lists.pop();
            }
        }
    }

    fn objects(&mut self) -> Result<usize, String> {
        let version = self.line()?;
        if version != "** LambdaMOO Database, Format Version 4 **" {
            return Err("expected a LambdaMOO format-4 textdump".into());
        }
        self.push(0, "version", Value::String(version));
        let objects = self.count("objects", "")?;
        let programs = self.count("programs", "")?;
        self.count("obsolete", "")?;
        for _ in 0..self.count("users", "")? {
            let start = self.pos;
            let user = self
                .line()?
                .parse()
                .map_err(|_| format!("invalid user at byte {start}"))?;
            self.push(start, "user", Value::Object(user));
        }
        for slot in 0..objects {
            let start = self.pos;
            let header = self.line()?;
            let address = self.parse("slot", start)?;
            if address
                .root()
                .find_rule("digits")
                .unwrap()
                .text()
                .parse::<usize>()
                != Ok(slot)
            {
                return Err(format!("expected object #{slot} at byte {start}"));
            }
            if header.ends_with(" recycled") {
                self.push(start, "recycled", Value::Object(slot as i64));
                continue;
            }
            let id = self.push(start, "object", Value::Object(slot as i64));
            self.fields("object-info", 10)?;
            for _ in 0..self.count("verbs", "")? {
                let verb = self.record("verb-definition");
                self.fields("verb-info", 4)?;
                self.close(verb);
            }
            for _ in 0..self.count("property-names", "")? {
                self.string("property-name")?;
            }
            for _ in 0..self.count("properties", "")? {
                let property = self.record("property");
                self.value()?;
                self.fields("property-info", 2)?;
                self.close(property);
            }
            self.close(id);
        }
        Ok(programs)
    }

    // Keep the terminator in the region. The verb's final predicate
    // inspects it before the enclosing program consumes it.
    fn program_span(&mut self, rule: &str) -> Result<Span, String> {
        let start = self.pos;
        if rule == "program" {
            self.line()?;
        }
        while self.line()? != "." {}
        Ok(Span::new(start, self.pos))
    }

    fn program(&mut self, rule: &'static str) -> Result<Verb<'s>, String> {
        let Span { start, end } = self.program_span(rule)?;
        let v = Verb::parse_region(&mut self.parser, rule, &self.file[start..end], start)
            .map_err(|err| format!("{rule} at byte {start}: {err}"))?;
        self.push(start, rule, Value::Record);
        Ok(v)
    }

    fn numbers(&mut self, rule: &'static str, expected: usize) -> Result<(), String> {
        let start = self.pos;
        let line = self.line()?;
        self.parse(rule, start)?;
        if line.split_whitespace().count() != expected {
            return Err(format!(
                "expected {expected} fields in {rule} at byte {start}"
            ));
        }
        self.push(start, rule, Value::String(line));
        Ok(())
    }

    fn tasks(&mut self) -> Result<(), String> {
        if self.count("clocks", " clocks")? != 0 {
            return Err("legacy clocks are unsupported".into());
        }
        for _ in 0..self.count("queued", " queued tasks")? {
            let task = self.record("task");
            self.numbers("task-info", 4)?;
            self.value()?;
            self.numbers("activation", 9)?;
            for name in [
                "argstr",
                "dobjstr",
                "iobjstr",
                "prepstr",
                "verb",
                "verb-name",
            ] {
                self.string(name)?;
            }
            for _ in 0..self.count("variables", " variables")? {
                self.string("variable")?;
                self.value()?;
            }
            self.program("task-program")?;
            self.close(task);
        }
        if self.count("suspended", " suspended tasks")? != 0 {
            return Err("suspended VM frames are unsupported".into());
        }
        for _ in 0..self.count("connections", " active connections with listeners")? {
            self.numbers("connection", 2)?;
        }
        self.finish()
    }

    fn finish(&self) -> Result<(), String> {
        if self.pos == self.file.len() {
            Ok(())
        } else {
            Err(format!("trailing data at byte {}", self.pos))
        }
    }
}

pub(super) fn parse_value(file: &str) -> Result<Catalog<'_>, String> {
    let grammar = compose([include_str!("../values.arbeto")]);
    let mut input = Reader::new(file, &grammar);
    input.value()?;
    input.finish()?;
    Ok(input.catalog)
}

pub(super) fn visit<'s>(
    file: &'s str,
    mut visit_program: impl FnMut(&'s str, &Verb<'s>),
) -> Result<Catalog<'s>, String> {
    let grammar = compose([
        include_str!("../verb.arbeto"),
        include_str!("../values.arbeto"),
        include_str!("../textdump.arbeto"),
    ]);
    let mut input = Reader::new(file, &grammar);
    for _ in 0..input.objects()? {
        let program = input.program("program")?;
        let address = program
            .syntax
            .root()
            .find_rule("address")
            .expect("program header");
        visit_program(address.text(), &program);
    }
    input.tasks()?;
    Ok(input.catalog)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERSION: &str = "** LambdaMOO Database, Format Version 4 **\n";

    fn check_index(index: &Catalog<'_>, file: &str) {
        let mut cursor = 0;
        let mut id = 0;
        while id < index.0.len() {
            let field = &index.0[id];
            assert_eq!(field.span.start, cursor);
            cursor = field.span.end;
            id = field.next;
        }
        assert_eq!(cursor, file.len());
        for (id, field) in index.0.iter().enumerate() {
            assert!(id < field.next && field.next <= index.0.len());
            assert!(file.get(field.span.start..field.span.end).is_some());
            let mut child = id + 1;
            let mut count = 0;
            while child < field.next {
                let nested = &index.0[child];
                assert!(field.span.contains_span(nested.span));
                child = nested.next;
                count += 1;
            }
            assert_eq!(child, field.next);
            if let Value::List(len) = field.value {
                assert_eq!(len, count);
            }
        }
    }

    #[test]
    fn typed_values_share_a_flat_index_and_reject_invalid_payloads() {
        let file = "4\n6\n0\n-7\n1\n42\n2\n\n3\n15\n4\n2\n5\n6\n9\n-1.25e2\n";
        let index = parse_value(file).unwrap();
        check_index(&index, file);
        for (f, v) in index.0.iter().zip([
            Value::List(6),
            Value::Integer(-7),
            Value::Object(42),
            Value::String(""),
            Value::Error(15),
            Value::List(2),
            Value::Clear,
            Value::Unset,
            Value::Float(-125.),
        ]) {
            assert_eq!(f.value, v);
        }
        assert_eq!(index.0[5].next, 8);
        for bad in [
            "4\n2\n5\n",
            "5\n6\n",
            "3\n16\n",
            "9\n1e999\n",
            "7\n1\n",
            "0\n1.0\n",
            "1\n#42\n",
        ] {
            assert!(parse_value(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn rejects_unsupported_or_trailing_state() {
        for tail in [
            "1 suspended tasks\n",
            "0 suspended tasks\n0 active connections with listeners\nextra\n",
        ] {
            let file = format!("{VERSION}0\n0\n0\n0\n0 clocks\n0 queued tasks\n{tail}");
            assert!(visit(&file, |_, _| panic!()).is_err());
        }
    }

    #[test]
    fn a_header_in_a_property_is_data_and_empty_programs_are_valid() {
        let metadata = concat!(
            "2\n2\n0\n1\n0\n#0\nExample\n\n0\n0\n-1\n-1\n-1\n-1\n-1\n-1\n",
            "2\nping\n0\n173\n-1\nempty\n0\n173\n-1\n",
            "1\nexample\n1\n4\n2\n2\n#4:7\n2\n.\n0\n1\n#1 recycled\n"
        );
        let first = "#0:0\n /* π */ return #42:ping();\n.\n";
        let second = "#0:1\n.\n";
        let file =
            format!("{VERSION}{metadata}{first}{second}0 clocks\n0 queued tasks\n0 suspended tasks\n0 active connections with listeners\n").replace('\n', "\r\n");
        let mut addresses = vec![];
        let index = visit(&file, |address, v| {
            v.ast.check(v.syntax.root());
            addresses.push(address);
            let record = v
                .syntax
                .root()
                .leaves()
                .map(|n| n.text())
                .collect::<String>();
            assert_eq!(
                record,
                if address == "#0:0" { first } else { second }.replace('\n', "\r\n")
            );
            if address == "#0:0" {
                let call = v.syntax.root().find_rule("call").unwrap();
                assert_eq!(call.span().start, file.find(":ping").unwrap());
            }
        })
        .unwrap();
        check_index(&index, &file);
        for (label, value) in [
            ("name", Value::String("Example")),
            ("names", Value::String("ping")),
            ("value", Value::String("#4:7")),
            ("permissions", Value::Integer(173)),
            ("recycled", Value::Object(1)),
        ] {
            assert!(
                index.0.iter().any(|f| f.name == label && f.value == value),
                "{label}"
            );
        }
        assert_eq!(addresses, ["#0:0", "#0:1"]);
    }

    #[test]
    fn reframe_programs_before_reusing_verb_syntax() {
        let grammar = compose([
            include_str!("../verb.arbeto"),
            include_str!("../values.arbeto"),
            include_str!("../textdump.arbeto"),
        ]);
        let mut doc = arbeto::Document::new(grammar.parser(), "program");
        // Start at the counted program section, after the object records.
        // Reading exactly two programs must also reach the next section.
        let frames = |file: &str| -> Result<_, String> {
            let mut reader = Reader::new(file, &grammar);
            let first = reader.program_span("program")?;
            let second = reader.program_span("program")?;
            if reader.line()? != "0 clocks" {
                return Err("program count disagrees with framing".into());
            }
            Ok([first, second])
        };
        let snapshot = |body: &str| {
            format!("#0:0\n{body}\n.\n#0:1\nreturn (;\n.\n0 clocks\n").replace('\n', "\r\n")
        };
        for (body, count) in [
            ("return foo;", 2),
            ("/* π */ return foo();", 1),
            ("return foo(;", 1),
            ("return foo;", 1),
        ] {
            let file = snapshot(body);
            let spans = frames(&file).unwrap();
            let update = doc.update(doc.revision(), &file, &spans).unwrap();
            assert_eq!(update.parsed, 0..count);
            for (region, span) in doc.regions().iter().zip(spans) {
                let text = &file[span.start..span.end];
                let fresh = grammar.parser().inspect("program", text, span.start);
                assert_eq!(region.root(), fresh.root());
                assert_eq!(region.errors, fresh.errors);
                assert_eq!(
                    region.root().leaves().map(|n| n.text()).collect::<String>(),
                    text
                );
            }
            assert_eq!(doc.regions()[0].errors.is_empty(), body != "return foo(;");
            assert!(!doc.regions()[1].errors.is_empty());
        }
        // An inserted terminator invalidates the host framing. Keep the
        // last accepted revision until the record count is consistent.
        let broken = snapshot("return foo;\n.\n#0:2");
        assert!(frames(&broken).is_err());
        assert_eq!(doc.revision(), 4);
    }

    #[test]
    fn reject_invalid_framing_and_keep_program_failures_local() {
        for records in [
            "#0::1\n.\n",
            "#0:1\nreturn;\n",
            "#0:1\n/*\n.\n#0:2\n*/\n.\n",
        ] {
            let file = format!("{VERSION}0\n1\n0\n0\n{records}");
            assert!(visit(&file, |_, _| panic!("unexpected program")).is_err());
        }
    }

    #[test]
    #[ignore = "set LAMBDACORE_DB to the uncompressed LambdaCore-17May04.db"]
    fn lambda_core() {
        let path = std::env::var_os("LAMBDACORE_DB").expect("set LAMBDACORE_DB");
        let file = std::fs::read_to_string(path).expect("read LambdaCore database");
        let mut count = 0;
        let mut nodes = 0;
        let index = visit(&file, |_, v| {
            v.ast.check(v.syntax.root());
            for id in v.ast.ids() {
                let span = v.ast[id].span;
                assert_eq!(v.text(id), &file[span.start..span.end]);
                nodes += 1;
            }
            let span = v.syntax.root().span();
            assert_eq!(
                v.syntax
                    .root()
                    .leaves()
                    .map(|n| n.text())
                    .collect::<String>(),
                &file[span.start..span.end]
            );
            count += 1;
        })
        .unwrap();
        check_index(&index, &file);
        let records = |name| index.0.iter().filter(|f| f.name == name).count();
        assert_eq!(records("object") + records("recycled"), 97);
        assert_eq!(records("task-program"), 1);
        println!(
            "{count} verbs, {nodes} indexed nodes, {} properties, {} values, {} fields",
            records("property"),
            records("value"),
            index.0.len()
        );
        assert_eq!(count, 1727);
    }
}
