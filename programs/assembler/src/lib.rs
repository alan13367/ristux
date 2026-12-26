//! An assembler for x86-64: text in the syntax of Intel or AT&T becomes an object file for the
//! linker. It knows what the assemblers of GNU and LLVM know, as far as programs in Rust use it.
//! The encoding of the instructions comes from the crate `iced-x86`.

mod expression;
mod frames;
mod instruction;
mod lines;
mod names;
mod object;
mod operand;
mod program;

/// What is wrong, and in which line. The number is zero when it is about all of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub line: usize,
    pub message: String,
}

/// Assembles a program and returns the object file.
pub fn assemble(source: &str) -> Result<Vec<u8>, Vec<Error>> {
    lines::assemble(source)
}
