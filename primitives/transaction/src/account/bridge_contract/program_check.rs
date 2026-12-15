use std::{collections::BTreeMap, fmt};

use super::core::{ValidationOp, ValidationProgram};

/// Why a validation program can never release, whatever record it reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnreleasableProgram {
    /// Every path through the program fails.
    NoPathCompletes,
    /// No path through the program stores this name.
    NotStored(&'static str),
    /// Every path that stores this name stores a value of the wrong type.
    WrongType(&'static str),
}

impl fmt::Display for UnreleasableProgram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnreleasableProgram::NoPathCompletes => {
                write!(f, "every path through the program fails")
            }
            UnreleasableProgram::NotStored(name) => write!(f, "no path stores {name}"),
            UnreleasableProgram::WrongType(name) => {
                write!(f, "every path stores {name} with the wrong type")
            }
        }
    }
}

/// The types a value may have at a point of a program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Types(u8);

impl Types {
    const U64: Types = Types(0b001);
    const U32: Types = Types(0b010);
    const BYTES: Types = Types(0b100);
    const NUMBER: Types = Types(0b011);
    const ANY: Types = Types(0b111);

    fn union(self, other: Types) -> Types {
        Types(self.0 | other.0)
    }

    fn intersects(self, other: Types) -> bool {
        self.0 & other.0 != 0
    }
}

/// The names a release reads from its program's storage, and the types it accepts for each.
const RELEASE_FIELDS: [(&str, Types); 6] = [
    ("amount", Types::NUMBER),
    ("target_address", Types::BYTES),
    ("target_nonce", Types::NUMBER),
    ("target_chain_id", Types::NUMBER),
    ("source_contract", Types::BYTES),
    ("bridge_address", Types::BYTES),
];

/// What the program may hold at one operation, over every path that reaches it.
#[derive(Clone, Debug)]
struct State {
    /// The types of the values on the stack, top last. `None` once paths whose stacks differ in
    /// depth have joined: any value may then be popped.
    stack: Option<Vec<Types>>,
    /// Each name a path has stored, with the types it may hold.
    stored: BTreeMap<String, Types>,
}

impl State {
    /// Pops a value, or returns `None` if the stack is surely empty.
    fn pop(&mut self) -> Option<Types> {
        match &mut self.stack {
            Some(stack) => stack.pop(),
            None => Some(Types::ANY),
        }
    }

    /// Pops a value an operation reads as a number, or returns `None` if it surely isn't one.
    fn pop_number(&mut self) -> Option<()> {
        self.pop()
            .filter(|types| types.intersects(Types::NUMBER))
            .map(|_| ())
    }

    fn push(&mut self, types: Types) {
        if let Some(stack) = &mut self.stack {
            stack.push(types);
        }
    }

    /// Applies `op`, or returns `None` if it fails whatever the record.
    fn apply(&mut self, op: &ValidationOp) -> Option<()> {
        match op {
            ValidationOp::PushConst(_) => self.push(Types::U64),
            ValidationOp::LoadBytes => {
                self.pop_number()?;
                self.pop_number()?;
                self.push(Types::BYTES);
            }
            ValidationOp::LoadAddress => {
                self.pop_number()?;
                self.push(Types::BYTES);
            }
            ValidationOp::LoadU32(_) => {
                self.pop_number()?;
                self.push(Types::U32);
            }
            ValidationOp::LoadEvmU64Scaled(0) => return None,
            ValidationOp::LoadU64(_)
            | ValidationOp::LoadEvmU64
            | ValidationOp::LoadEvmU64Scaled(_)
            | ValidationOp::IsZero
            | ValidationOp::Not => {
                self.pop_number()?;
                self.push(Types::U64);
            }
            // Extraction refuses these: a release has no deposit to compare with.
            ValidationOp::PushExpectedAmount
            | ValidationOp::PushExpectedAddress
            | ValidationOp::PushExpectedNonce
            | ValidationOp::PushExpectedValidityHeight
            | ValidationOp::Assert => return None,
            ValidationOp::Add
            | ValidationOp::Sub
            | ValidationOp::Mul
            | ValidationOp::Div
            | ValidationOp::Mod
            | ValidationOp::Lt
            | ValidationOp::Gt
            | ValidationOp::And
            | ValidationOp::Or => {
                self.pop_number()?;
                self.pop_number()?;
                self.push(Types::U64);
            }
            ValidationOp::Eq => {
                self.pop()?;
                self.pop()?;
                self.push(Types::U64);
            }
            ValidationOp::Dup => {
                if let Some(stack) = &mut self.stack {
                    let top = *stack.last()?;
                    stack.push(top);
                }
            }
            ValidationOp::Swap => {
                if let Some(stack) = &mut self.stack {
                    let len = stack.len();
                    if len < 2 {
                        return None;
                    }
                    stack.swap(len - 1, len - 2);
                }
            }
            ValidationOp::Pop => {
                self.pop()?;
            }
            ValidationOp::JumpIfZero(_) => self.pop_number()?,
            ValidationOp::Store(name) => {
                let types = self.pop()?;
                self.stored.insert(name.clone(), types);
            }
            ValidationOp::Load(name) => {
                let types = *self.stored.get(name)?;
                self.push(types);
            }
        }
        Some(())
    }

    /// Joins the state of another path into this one.
    fn join(&mut self, other: State) {
        self.stack = match (self.stack.take(), other.stack) {
            (Some(mut stack), Some(other)) if stack.len() == other.len() => {
                for (types, other) in stack.iter_mut().zip(other) {
                    *types = types.union(other);
                }
                Some(stack)
            }
            _ => None,
        };
        for (name, types) in other.stored {
            self.stored
                .entry(name)
                .and_modify(|stored| *stored = stored.union(types))
                .or_insert(types);
        }
    }
}

impl ValidationProgram {
    /// Refuses a program that no record can make release.
    ///
    /// Jumps only go forward, so the operations are visited in order, each once, with the
    /// joined state of every path that reaches it. A failure is reported only where every path
    /// fails, or where no path stores a name the release reads with a type it accepts. Failures
    /// that depend on the record, such as a read past its end, aren't reported. A program this
    /// accepts may still never release, but one it refuses surely can't.
    pub fn check_releasable(&self) -> Result<(), UnreleasableProgram> {
        let len = self.operations.len();
        let mut states: Vec<Option<State>> = vec![None; len + 1];
        states[0] = Some(State {
            stack: Some(Vec::new()),
            stored: BTreeMap::new(),
        });

        for (pc, op) in self.operations.iter().enumerate() {
            let Some(mut state) = states[pc].take() else {
                continue;
            };
            if state.apply(op).is_none() {
                continue;
            }
            let mut successors = vec![pc + 1];
            if let ValidationOp::JumpIfZero(skip @ 1..) = op {
                successors.push(pc.saturating_add(*skip).saturating_add(1).min(len));
            }
            for successor in successors {
                match &mut states[successor] {
                    Some(joined) => joined.join(state.clone()),
                    empty => *empty = Some(state.clone()),
                }
            }
        }

        let end = states[len]
            .take()
            .ok_or(UnreleasableProgram::NoPathCompletes)?;
        for (name, accepted) in RELEASE_FIELDS {
            match end.stored.get(name) {
                None => return Err(UnreleasableProgram::NotStored(name)),
                Some(types) if !types.intersects(accepted) => {
                    return Err(UnreleasableProgram::WrongType(name))
                }
                Some(_) => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_contract::Endianness;

    fn store(name: &str) -> ValidationOp {
        ValidationOp::Store(name.to_string())
    }

    /// Reads each of the six names from a fixed offset, with `load` for `name`.
    fn program_reading(name: &str, load: ValidationOp) -> Vec<ValidationOp> {
        let le = Endianness::LittleEndian;
        [
            ("target_address", ValidationOp::LoadAddress),
            ("amount", ValidationOp::LoadU64(le)),
            ("target_nonce", ValidationOp::LoadU64(le)),
            ("target_chain_id", ValidationOp::LoadU32(le)),
            ("source_contract", ValidationOp::LoadAddress),
            ("bridge_address", ValidationOp::LoadAddress),
        ]
        .into_iter()
        .enumerate()
        .flat_map(|(i, (field, op))| {
            let op = if field == name { load.clone() } else { op };
            [ValidationOp::PushConst(20 * i as u64), op, store(field)]
        })
        .collect()
    }

    fn releasable() -> Vec<ValidationOp> {
        program_reading("", ValidationOp::Pop)
    }

    fn check(operations: Vec<ValidationOp>) -> Result<(), UnreleasableProgram> {
        ValidationProgram::new(operations).check_releasable()
    }

    #[test]
    fn a_program_storing_the_six_names_can_release() {
        assert_eq!(check(releasable()), Ok(()));
    }

    #[test]
    fn a_program_must_store_each_name() {
        assert_eq!(check(vec![]), Err(UnreleasableProgram::NotStored("amount")));
        for (name, _) in RELEASE_FIELDS {
            let without: Vec<_> = releasable()
                .chunks(3)
                .filter(|load| load[2] != store(name))
                .flatten()
                .cloned()
                .collect();
            assert_eq!(check(without), Err(UnreleasableProgram::NotStored(name)));

            let misspelt = releasable()
                .into_iter()
                .map(|op| {
                    if op == store(name) {
                        store(&name.to_uppercase())
                    } else {
                        op
                    }
                })
                .collect();
            assert_eq!(check(misspelt), Err(UnreleasableProgram::NotStored(name)));
        }
    }

    #[test]
    fn a_program_must_store_each_name_with_a_type_the_release_accepts() {
        let le = Endianness::LittleEndian;
        for (name, load) in [
            ("amount", ValidationOp::LoadAddress),
            ("target_nonce", ValidationOp::LoadAddress),
            ("target_chain_id", ValidationOp::LoadAddress),
            ("target_address", ValidationOp::LoadU64(le)),
            ("source_contract", ValidationOp::LoadU32(le)),
            ("bridge_address", ValidationOp::LoadEvmU64),
        ] {
            assert_eq!(
                check(program_reading(name, load)),
                Err(UnreleasableProgram::WrongType(name))
            );
        }

        // Either number type is accepted where a number is read.
        for name in ["amount", "target_nonce", "target_chain_id"] {
            assert_eq!(
                check(program_reading(name, ValidationOp::LoadU32(le))),
                Ok(())
            );
            assert_eq!(
                check(program_reading(name, ValidationOp::LoadEvmU64)),
                Ok(())
            );
        }

        // The last store on a path is what the release reads.
        let mut overwritten = releasable();
        overwritten.extend([
            ValidationOp::PushConst(0),
            ValidationOp::LoadAddress,
            store("amount"),
        ]);
        assert_eq!(
            check(overwritten),
            Err(UnreleasableProgram::WrongType("amount"))
        );
    }

    #[test]
    fn a_program_failing_on_every_path_is_refused() {
        let le = Endianness::LittleEndian;
        let failing_first = [
            // Underflows.
            vec![ValidationOp::Pop],
            vec![ValidationOp::Dup],
            vec![ValidationOp::PushConst(0), ValidationOp::Swap],
            vec![ValidationOp::PushConst(0), ValidationOp::Add],
            vec![ValidationOp::PushConst(0), ValidationOp::LoadBytes],
            vec![ValidationOp::PushConst(0), ValidationOp::Eq],
            vec![store("amount")],
            // Bytes read as a number.
            vec![
                ValidationOp::PushConst(0),
                ValidationOp::LoadAddress,
                ValidationOp::LoadU64(le),
            ],
            vec![
                ValidationOp::PushConst(0),
                ValidationOp::LoadAddress,
                ValidationOp::Not,
            ],
            vec![
                ValidationOp::PushConst(0),
                ValidationOp::LoadAddress,
                ValidationOp::JumpIfZero(0),
            ],
            // A name never stored before.
            vec![ValidationOp::Load("amount".to_string())],
            // No deposit to compare with, and a zero divisor.
            vec![ValidationOp::PushExpectedAmount],
            vec![ValidationOp::PushConst(1), ValidationOp::Assert],
            vec![
                ValidationOp::PushConst(0),
                ValidationOp::LoadEvmU64Scaled(0),
            ],
        ];
        for mut operations in failing_first {
            operations.extend(releasable());
            assert_eq!(
                check(operations.clone()),
                Err(UnreleasableProgram::NoPathCompletes),
                "{operations:?}"
            );
        }
    }

    #[test]
    fn a_program_releases_if_some_path_does() {
        // Jump over a failing operation, or don't: one path completes.
        let mut skipping_a_failure = vec![
            ValidationOp::PushConst(0),
            ValidationOp::JumpIfZero(1),
            ValidationOp::Pop,
        ];
        skipping_a_failure.extend(releasable());
        assert_eq!(check(skipping_a_failure), Ok(()));

        // Store the amount on one branch only.
        let mut one_branch_stores = releasable();
        let amount = one_branch_stores
            .iter()
            .position(|op| *op == store("amount"))
            .unwrap();
        one_branch_stores.splice(
            amount - 2..amount - 2,
            [ValidationOp::PushConst(1), ValidationOp::JumpIfZero(3)],
        );
        assert_eq!(check(one_branch_stores), Ok(()));

        // A jump past the end ends the program.
        let mut jumping_out = releasable();
        jumping_out.extend([
            ValidationOp::PushConst(0),
            ValidationOp::JumpIfZero(usize::MAX),
        ]);
        assert_eq!(check(jumping_out), Ok(()));
    }

    #[test]
    fn stack_operations_keep_the_types_they_move() {
        let le = Endianness::LittleEndian;
        let with = |prefix: Vec<ValidationOp>| [prefix, releasable()].concat();

        // `Swap` puts the bytes on top, where a number is read.
        let swapped = vec![
            ValidationOp::PushConst(0),
            ValidationOp::LoadAddress,
            ValidationOp::PushConst(5),
            ValidationOp::Swap,
        ];
        assert_eq!(
            check(with([swapped.clone(), vec![ValidationOp::IsZero]].concat())),
            Err(UnreleasableProgram::NoPathCompletes)
        );
        assert_eq!(
            check(with(
                [swapped, vec![ValidationOp::Pop, ValidationOp::IsZero]].concat()
            )),
            Ok(())
        );

        // `Dup` copies the bytes, and both copies are stored as bytes.
        let mut duplicated = vec![
            ValidationOp::PushConst(0),
            ValidationOp::LoadAddress,
            ValidationOp::Dup,
            store("source_contract"),
            store("bridge_address"),
        ];
        duplicated.extend(
            releasable()
                .chunks(3)
                .filter(|load| load[2] != store("source_contract"))
                .filter(|load| load[2] != store("bridge_address"))
                .flatten()
                .cloned(),
        );
        assert_eq!(check(duplicated), Ok(()));

        // `Eq` compares bytes too.
        let compared = vec![
            ValidationOp::PushConst(0),
            ValidationOp::LoadAddress,
            ValidationOp::Dup,
            ValidationOp::Eq,
            ValidationOp::IsZero,
            ValidationOp::Pop,
        ];
        assert_eq!(check(with(compared)), Ok(()));

        // `JumpIfZero` pops its condition, whichever way it goes.
        let jumped = vec![
            ValidationOp::PushConst(1),
            ValidationOp::JumpIfZero(0),
            ValidationOp::Pop,
        ];
        assert_eq!(
            check(with(jumped)),
            Err(UnreleasableProgram::NoPathCompletes)
        );

        // `Dup` and `Swap` after paths whose stacks differ in depth have joined. The record
        // decides the path, and either completes.
        let joined = vec![
            ValidationOp::PushConst(7),
            ValidationOp::PushConst(0),
            ValidationOp::LoadU64(le),
            ValidationOp::JumpIfZero(1),
            ValidationOp::PushConst(8),
            ValidationOp::Dup,
            ValidationOp::Swap,
            ValidationOp::Pop,
            ValidationOp::Pop,
        ];
        assert_eq!(check(with(joined)), Ok(()));
    }

    #[test]
    fn paths_with_stacks_of_different_depths_join() {
        // One branch leaves an extra value. After the join any pop may succeed.
        let mut operations = vec![
            ValidationOp::PushConst(7),
            ValidationOp::PushConst(0),
            ValidationOp::JumpIfZero(1),
            ValidationOp::Pop,
            ValidationOp::Pop,
        ];
        operations.extend(releasable());
        assert_eq!(check(operations), Ok(()));

        // With stacks of the same depth, the types are joined: a bytes value on one path and a
        // number on the other may be read as a number. The record decides the path.
        let mut operations = vec![
            ValidationOp::PushConst(0),
            ValidationOp::LoadAddress,
            ValidationOp::PushConst(0),
            ValidationOp::LoadU64(Endianness::LittleEndian),
            ValidationOp::JumpIfZero(2),
            ValidationOp::Pop,
            ValidationOp::PushConst(1),
            ValidationOp::IsZero,
            ValidationOp::Pop,
        ];
        operations.extend(releasable());
        assert_eq!(check(operations), Ok(()));
    }
}
