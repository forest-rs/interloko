//! Locate the program section of a classic format-4 dump without loading
//! objects. Bound one record at a time so the verb parser cannot read into
//! the next program, even inside an unterminated comment.

use super::{Verb, grammar, parse_grammar_source_full};

pub(super) fn visit<'s>(
    file: &'s str,
    mut visit_program: impl FnMut(&'s str, &Verb<'s>),
) -> Result<(), String> {
    let mut grammar = grammar();
    grammar
        .push_layer(parse_grammar_source_full(include_str!(
            "../textdump.grammar"
        )))
        .expect("valid textdump layer");
    let mut input = Lines { rest: file };
    let count = input.skip_objects()?;
    for _ in 0..count {
        let start = file.len() - input.rest.len();
        let record = input.record()?;
        let program = Verb::parse_region(&grammar, "program", record, start)
            .map_err(|err| format!("program at byte {start}: {err}"))?;
        let address = program.syntax.find_rule("address").expect("program header");
        visit_program(address.text, &program);
    }
    // Clocks, tasks and connections lie outside the program section.
    Ok(())
}

struct Lines<'s> {
    rest: &'s str,
}

impl<'s> Lines<'s> {
    fn line(&mut self) -> Result<&'s str, String> {
        let (line, rest) = self.rest.split_once('\n').ok_or("truncated textdump")?;
        self.rest = rest;
        Ok(line.strip_suffix('\r').unwrap_or(line))
    }

    fn count(&mut self) -> Result<usize, String> {
        self.line()?
            .parse()
            .map_err(|_| "invalid textdump count".into())
    }

    fn skip(&mut self, lines: usize) -> Result<(), String> {
        for _ in 0..lines {
            self.line()?;
        }
        Ok(())
    }

    fn skip_objects(&mut self) -> Result<usize, String> {
        if self.line()? != "** LambdaMOO Database, Format Version 4 **" {
            return Err("expected a LambdaMOO format-4 textdump".into());
        }
        let objects = self.count()?;
        let programs = self.count()?;
        self.line()?; // obsolete count
        let users = self.count()?;
        self.skip(users)?;
        for slot in 0..objects {
            let header = self.line()?;
            if header == format!("#{slot} recycled") {
                continue;
            }
            if header != format!("#{slot}") {
                return Err(format!("expected object #{slot}"));
            }
            self.skip(10)?; // name, handles, flags, owner and six links
            for _ in 0..self.count()? {
                self.skip(4)?; // verb definition
            }
            let properties = self.count()?;
            self.skip(properties)?;
            for _ in 0..self.count()? {
                self.skip_value()?;
                self.skip(2)?; // owner and permissions
            }
        }
        Ok(programs)
    }

    // Inline list lengths let us skip even deeply nested values iteratively.
    fn skip_value(&mut self) -> Result<(), String> {
        let mut remaining = 1usize;
        while remaining > 0 {
            remaining -= 1;
            match self.line()? {
                "0" | "1" | "2" | "3" | "9" => self.skip(1)?,
                "4" => {
                    remaining = remaining
                        .checked_add(self.count()?)
                        .ok_or("list size overflow")?
                }
                "5" | "6" => {}
                tag => return Err(format!("unsupported property type {tag}")),
            }
        }
        Ok(())
    }

    fn record(&mut self) -> Result<&'s str, String> {
        let start = self.rest;
        self.line()?; // address, checked by the grammar
        while self.line()? != "." {}
        Ok(&start[..start.len() - self.rest.len()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERSION: &str = "** LambdaMOO Database, Format Version 4 **\n";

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
            format!("{VERSION}{metadata}{first}{second}0 clocks\n#5:5\n").replace('\n', "\r\n");
        let mut addresses = vec![];
        visit(&file, |address, v| {
            v.ast.check(&v.syntax);
            addresses.push(address);
            let record = v.syntax.leaves().map(|n| n.text).collect::<String>();
            assert_eq!(
                record,
                if address == "#0:0" { first } else { second }.replace('\n', "\r\n")
            );
            if address == "#0:0" {
                let call = v.syntax.find_rule("call").unwrap();
                assert_eq!(call.span.start, file.find(":ping").unwrap());
            }
        })
        .unwrap();
        assert_eq!(addresses, ["#0:0", "#0:1"]);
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
        visit(&file, |_, v| {
            v.ast.check(&v.syntax);
            for id in v.ast.ids() {
                let span = v.ast[id].span;
                assert_eq!(v.text(id), &file[span.start..span.end]);
                nodes += 1;
            }
            let span = v.syntax.span;
            assert_eq!(
                v.syntax.leaves().map(|n| n.text).collect::<String>(),
                &file[span.start..span.end]
            );
            count += 1;
        })
        .unwrap();
        println!("{count} verbs, {nodes} indexed nodes");
        assert_eq!(count, 1727);
    }
}
