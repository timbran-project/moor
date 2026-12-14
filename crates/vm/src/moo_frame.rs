// Copyright (C) 2026 Ryan Daum <ryan.daum@gmail.com> This program is free
// software: you can redistribute it and/or modify it under the terms of the GNU
// Affero General Public License as published by the Free Software Foundation,
// version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT
// ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
// FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more
// details.
//
// You should have received a copy of the GNU Affero General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

use crate::environment::Environment;
use crate::vm_unwind::FinallyReason;
use moor_compiler::{Label, Op, Program};
pub use moor_var::program::program::CatchType;
use moor_var::{
    Error, Var,
    VarType::TYPE_NONE,
    program::{
        labels::Offset,
        names::{GlobalName, Name},
    },
    v_empty_str, v_none, v_nothing,
};
use std::sync::LazyLock;
use std::{cmp::max, num::NonZeroUsize};
use strum::EnumCount;

/// Stable pointer to a program held by a task-local program cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CachedProgramPtr(NonZeroUsize);

impl CachedProgramPtr {
    /// Build a cached-program pointer from a program reference.
    ///
    /// # Safety
    ///
    /// The referenced program must remain at the same address for as long as any frame can hold
    /// this pointer.
    #[inline]
    pub unsafe fn from_program(program: &Program) -> Self {
        let ptr = program as *const Program as usize;
        Self(NonZeroUsize::new(ptr).expect("Program pointers are non-null"))
    }

    #[inline]
    pub fn addr(self) -> usize {
        self.0.get()
    }

    #[inline]
    fn program_ref(self) -> &'static Program {
        // SAFETY: CachedProgramPtr is only constructed from a Program reference stored in the
        // task-local program cache. The cache keeps that allocation stable while a frame can hold
        // the pointer.
        unsafe { &*(self.0.get() as *const Program) }
    }
}

/// Stable handle to a program residing in a task-local program cache.
/// The pointer is valid for the duration of the owning task's transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProgramSlot {
    pub program_ptr: CachedProgramPtr,
    pub global_width: usize,
    pub main_max_stack: usize,
    pub main_max_scope_depth: usize,
}

/// Program backing for a frame.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameProgram {
    /// Program owned by the frame, used for serialized/suspended frames and direct construction.
    Materialized(Program),
    /// Pointer into a task-local program cache.
    Cached(CachedProgramPtr),
}

/// The MOO stack-frame specific portions of the activation:
///   the value stack, local variables, program, program counter, handler stack, etc.
#[derive(Debug, Clone, PartialEq)]
pub struct MooStackFrame {
    /// The program of the verb that is currently being executed.
    pub program: FrameProgram,
    /// The program counter.
    pub pc: u16,
    /// Where is the PC pointing to?
    pub pc_type: PcType,
    /// The values of the variables currently in scope, by their offset.
    pub environment: Environment,
    /// The value stack.
    pub valstack: Vec<Var>,
    /// A stack of active scopes. Used for catch and finally blocks and in the future for lexical
    /// scoping as well.
    pub scope_stack: Vec<Scope>,
    /// Payloads for active scopes that carry extra runtime state, indexed by `Scope::payload`.
    pub scope_payloads: Vec<ScopePayload>,
    /// Scratch space for PushTemp and PutTemp opcodes.
    pub temp: Var,
    /// Cold scratch stacks used by exception handling and lambda capture opcodes.
    pub scratch: Option<Box<FrameScratch>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcType {
    Main,
    ForkVector(Offset),
    Lambda(Offset),
}

/// The errors in a list of catch codes. A value that is not an error matches nothing, as in
/// LambdaMOO.
pub(crate) fn catch_list_errors(codes: &Var) -> impl Iterator<Item = &Error> {
    codes
        .as_list()
        .into_iter()
        .flat_map(|codes| codes.iter_ref())
        .filter_map(Var::as_error)
}

// Most guards have a single arm, even when they match several error codes.
pub type CatchHandlers = smallvec::SmallVec<[(CatchType, Label); 1]>;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FrameScratch {
    /// Scratch space for constructing the catch handlers for a forthcoming try scope.
    pub catch_stack: CatchHandlers,
    /// Scratch space for holding finally-reasons to be popped off the stack when a finally block
    /// is ended.
    pub finally_stack: Vec<FinallyReason>,
    /// Stack for captured variables during lambda creation.
    pub capture_stack: Vec<(Name, Var)>,
}

/// The kinds of block scopes that can be entered and exited, which far now are just catch and
/// finally blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeType {
    /// A scope that attempts to execute a block of code, and then executes the block of code at
    /// "Label" regardless of whether the block of code succeeded or failed.
    /// Note that `return` and `exit` are not considered failures.
    TryFinally(Label),
    TryCatch(CatchHandlers),
    If,
    Eif,
    While,
    For,
    /// For-sequence iteration state stored in scope instead of on stack
    /// For sequences: current_index tracks position, current_key is None
    /// For maps: current_key tracks the current key for efficient iteration
    ForSequence {
        sequence: Var,
        current_index: usize,
        current_key: Option<Var>,
        value_bind: Name,
        key_bind: Option<Name>,
        end_label: Label,
    },
    /// Integer for-range iteration state stored in scope instead of on stack.
    ForRangeInt {
        current: i64,
        end: i64,
        loop_variable: Name,
        end_label: Label,
    },
    /// Floating point for-range iteration state stored in scope instead of on stack.
    ForRangeFloat {
        current_bits: u64,
        end_bits: u64,
        loop_variable: Name,
        end_label: Label,
    },
    /// Numeric object for-range iteration state stored in scope instead of on stack.
    ForRangeObj {
        current: i32,
        end: i32,
        loop_variable: Name,
        end_label: Label,
    },
    Block,
    Comprehension,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForSequenceScope {
    pub sequence: Var,
    pub current_index: usize,
    pub current_key: Option<Var>,
    pub value_bind: Name,
    pub key_bind: Option<Name>,
    pub end_label: Label,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForRangeScope {
    Int {
        current: i64,
        end: i64,
        loop_variable: Name,
        end_label: Label,
    },
    Float {
        current_bits: u64,
        end_bits: u64,
        loop_variable: Name,
        end_label: Label,
    },
    Obj {
        current: i32,
        end: i32,
        loop_variable: Name,
        end_label: Label,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopePayload {
    TryCatch(CatchHandlers),
    /// The evaluated error codes of a single arm, kept as the list value they arrived in.
    CatchList {
        codes: Var,
        label: Label,
    },
    ForSequence(ForSequenceScope),
    ForRange(ForRangeScope),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScopeKind {
    TryFinally,
    TryCatch,
    If,
    Eif,
    While,
    For,
    ForSequence,
    ForRange,
    Block,
    Comprehension,
    /// A single catch arm held by the frame's program. The payload is its table index.
    LiteralCatch,
    /// A single arm that catches any error. The payload is its handler label.
    AnyCatch,
    /// A single arm whose error codes were computed at run time. The payload indexes a
    /// `ScopePayload::CatchList`.
    ListCatch,
}

/// A scope is a record of the current size of the valstack when it was created, and are
/// enter and exit scopes.
/// On entry, the current size of the valstack is stored in `valstack_pos`.
/// On exit, the valstack is eaten back to that size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub kind: ScopeKind,
    pub payload: u16,
    pub valstack_pos: u16,
    pub start_pos: u16,
    pub end_pos: u16,
    /// True if this scope has a variable environment.
    pub environment: bool,
}

static PARSE_EMPTY_STR: LazyLock<Var> = LazyLock::new(v_empty_str);
static PARSE_NOTHING: LazyLock<Var> = LazyLock::new(v_nothing);

impl MooStackFrame {
    #[inline(always)]
    fn narrow_u16(value: usize) -> u16 {
        debug_assert!(u16::try_from(value).is_ok());
        value as u16
    }

    #[inline]
    fn valstack_for_max_depth(max_depth: usize) -> Vec<Var> {
        Vec::with_capacity(max_depth)
    }

    #[inline]
    fn main_valstack_for_program(program: &Program) -> Vec<Var> {
        Self::valstack_for_max_depth(program.main_max_stack())
    }

    #[inline]
    fn scope_stack_for_max_depth(max_depth: usize) -> Vec<Scope> {
        Vec::with_capacity(max_depth)
    }

    #[inline]
    fn main_scope_stack_for_program(program: &Program) -> Vec<Scope> {
        Self::scope_stack_for_max_depth(program.main_max_scope_depth())
    }

    /// Create a new MOO stack frame with default environment.
    #[allow(dead_code)]
    pub fn new(program: Program) -> Self {
        let width = max(program.var_names().global_width(), GlobalName::COUNT);
        let valstack = Self::main_valstack_for_program(&program);
        let scope_stack = Self::main_scope_stack_for_program(&program);
        Self {
            program: FrameProgram::Materialized(program),
            environment: Environment::with_initial_scope(width),
            pc: 0,
            pc_type: PcType::Main,
            temp: v_none(),
            valstack,
            scope_stack,
            scope_payloads: Vec::new(),
            scratch: None,
        }
    }

    /// Create frame with all globals pre-populated (for top-level verb calls).
    #[inline]
    pub fn new_with_all_globals(
        program: Program,
        player: Var,
        this: Var,
        caller: Var,
        verb: Var,
        args: Var,
        argstr: Var,
    ) -> Self {
        let width = max(program.var_names().global_width(), GlobalName::COUNT);
        let valstack = Self::main_valstack_for_program(&program);
        let scope_stack = Self::main_scope_stack_for_program(&program);
        Self {
            program: FrameProgram::Materialized(program),
            environment: Environment::with_call_globals(
                player, this, caller, verb, args, argstr, width,
            ),
            pc: 0,
            pc_type: PcType::Main,
            temp: v_none(),
            valstack,
            scope_stack,
            scope_payloads: Vec::new(),
            scratch: None,
        }
    }

    /// Create frame with core globals and parsing globals copied from source (for nested calls).
    #[inline]
    pub fn new_with_globals_from_source(
        program: Program,
        player: Var,
        this: Var,
        caller: Var,
        verb: Var,
        args: Var,
        source_frame: &MooStackFrame,
    ) -> Self {
        let width = max(program.var_names().global_width(), GlobalName::COUNT);
        let valstack = Self::main_valstack_for_program(&program);
        let scope_stack = Self::main_scope_stack_for_program(&program);
        Self {
            program: FrameProgram::Materialized(program),
            environment: Environment::with_call_globals_copy_parsing(
                player,
                this,
                caller,
                verb,
                args,
                &source_frame.environment,
                width,
            ),
            pc: 0,
            pc_type: PcType::Main,
            temp: v_none(),
            valstack,
            scope_stack,
            scope_payloads: Vec::new(),
            scratch: None,
        }
    }

    /// Create a new frame with a pre-built environment (for lambdas).
    /// Uses v_none() as sentinel for uninitialized slots.
    pub fn with_environment(program: Program, environment: Vec<Vec<Var>>) -> Self {
        // Ensure global scope exists with proper width for global variables
        let global_width = max(program.var_names().global_width(), GlobalName::COUNT);
        let valstack = Self::main_valstack_for_program(&program);
        let scope_stack = Self::main_scope_stack_for_program(&program);
        let env = if environment.is_empty() {
            // No captured environment - just create global scope
            Environment::with_initial_scope(global_width)
        } else {
            let mut env = Environment::new();
            // Merge captured environment, ensuring scope 0 has enough room for globals
            for (scope_idx, scope) in environment.into_iter().enumerate() {
                let width = if scope_idx == 0 {
                    max(scope.len(), global_width)
                } else {
                    scope.len()
                };
                env.push_scope(width);
                for (i, var) in scope.into_iter().enumerate() {
                    if !var.is_none() {
                        env.set(env.len() - 1, i, var);
                    }
                }
            }
            env
        };

        Self {
            program: FrameProgram::Materialized(program),
            environment: env,
            pc: 0,
            pc_type: PcType::Main,
            temp: v_none(),
            valstack,
            scope_stack,
            scope_payloads: Vec::new(),
            scratch: None,
        }
    }

    #[inline]
    fn resolved_program_ptr(&self) -> *const Program {
        match &self.program {
            FrameProgram::Materialized(program) => program as *const Program,
            FrameProgram::Cached(ptr) => ptr.addr() as *const Program,
        }
    }

    #[inline]
    fn resolved_program(&self) -> &Program {
        // SAFETY: pointer comes either from self-owned Program or task-owned program cache.
        // It is used only for immediate, read-only access.
        unsafe { &*self.resolved_program_ptr() }
    }

    #[inline]
    fn try_resolved_program(&self) -> Option<&Program> {
        Some(self.resolved_program())
    }

    pub fn program_ref(&self) -> &Program {
        self.resolved_program()
    }

    #[inline]
    pub fn cached_program_ptr(&self) -> Option<CachedProgramPtr> {
        match &self.program {
            FrameProgram::Materialized(_) => None,
            FrameProgram::Cached(ptr) => Some(*ptr),
        }
    }

    pub fn materialize_program_from_slot(&mut self) {
        let FrameProgram::Cached(ptr) = &self.program else {
            return;
        };
        let program = ptr.program_ref().clone();
        self.program = FrameProgram::Materialized(program);
    }

    pub fn materialize_program_for_handoff(&mut self) {
        self.materialize_program_from_slot();
    }

    pub fn new_with_all_globals_from_slot(
        program_slot: ProgramSlot,
        player: Var,
        this: Var,
        caller: Var,
        verb: Var,
        args: Var,
        argstr: Var,
    ) -> Self {
        let width = max(program_slot.global_width, GlobalName::COUNT);
        let valstack = Self::valstack_for_max_depth(program_slot.main_max_stack);
        let scope_stack = Self::scope_stack_for_max_depth(program_slot.main_max_scope_depth);
        Self {
            program: FrameProgram::Cached(program_slot.program_ptr),
            environment: Environment::with_call_globals(
                player, this, caller, verb, args, argstr, width,
            ),
            pc: 0,
            pc_type: PcType::Main,
            temp: v_none(),
            valstack,
            scope_stack,
            scope_payloads: Vec::new(),
            scratch: None,
        }
    }

    pub fn new_with_globals_from_source_slot(
        program_slot: ProgramSlot,
        player: Var,
        this: Var,
        caller: Var,
        verb: Var,
        args: Var,
        source_frame: &MooStackFrame,
    ) -> Self {
        let width = max(program_slot.global_width, GlobalName::COUNT);
        let valstack = Self::valstack_for_max_depth(program_slot.main_max_stack);
        let scope_stack = Self::scope_stack_for_max_depth(program_slot.main_max_scope_depth);
        Self {
            program: FrameProgram::Cached(program_slot.program_ptr),
            environment: Environment::with_call_globals_copy_parsing(
                player,
                this,
                caller,
                verb,
                args,
                &source_frame.environment,
                width,
            ),
            pc: 0,
            pc_type: PcType::Main,
            temp: v_none(),
            valstack,
            scope_stack,
            scope_payloads: Vec::new(),
            scratch: None,
        }
    }

    pub fn opcodes(&self) -> &[Op] {
        let program = self.resolved_program();
        match self.pc_type {
            PcType::Main => program.main_vector(),
            PcType::ForkVector(fork_vector) => program.fork_vector(fork_vector),
            PcType::Lambda(lambda_offset) => program.lambda_program(lambda_offset).main_vector(),
        }
    }

    pub fn find_line_no(&self, pc: u16) -> Option<usize> {
        let program = self.try_resolved_program()?;
        match self.pc_type {
            PcType::Main => Some(program.line_num_for_position(pc as usize, 0)),
            PcType::ForkVector(fv) => Some(program.fork_line_num_for_position(fv, pc as usize)),
            PcType::Lambda(lambda_offset) => {
                let lambda_program = program.lambda_program(lambda_offset);
                Some(lambda_program.line_num_for_position(pc as usize, 0))
            }
        }
    }

    #[inline]
    fn scratch_mut(&mut self) -> &mut FrameScratch {
        self.scratch
            .get_or_insert_with(|| Box::new(FrameScratch::default()))
    }

    #[inline]
    pub fn catch_stack(&self) -> &[(CatchType, Label)] {
        self.scratch
            .as_ref()
            .map(|scratch| scratch.catch_stack.as_slice())
            .unwrap_or(&[])
    }

    #[inline]
    pub fn push_catch(&mut self, catch: CatchType, label: Label) {
        self.scratch_mut().catch_stack.push((catch, label));
    }

    #[inline]
    pub fn take_catch_stack(&mut self, count: usize) -> CatchHandlers {
        let pending = &mut self.scratch_mut().catch_stack;
        if count >= pending.len() {
            return std::mem::take(pending);
        }
        // A dynamic filter can itself contain a guard. Keep the enclosing guard's pending arms.
        pending.drain(pending.len() - count..).collect()
    }

    #[inline]
    pub fn finally_stack(&self) -> &[FinallyReason] {
        self.scratch
            .as_ref()
            .map(|scratch| scratch.finally_stack.as_slice())
            .unwrap_or(&[])
    }

    #[inline]
    pub fn push_finally_reason(&mut self, why: FinallyReason) {
        self.scratch_mut().finally_stack.push(why);
    }

    #[inline]
    pub fn pop_finally_reason(&mut self) -> Option<FinallyReason> {
        self.scratch
            .as_mut()
            .and_then(|scratch| scratch.finally_stack.pop())
    }

    #[inline]
    pub fn capture_stack(&self) -> &[(Name, Var)] {
        self.scratch
            .as_ref()
            .map(|scratch| scratch.capture_stack.as_slice())
            .unwrap_or(&[])
    }

    #[inline]
    pub fn push_capture(&mut self, name: Name, value: Var) {
        self.scratch_mut().capture_stack.push((name, value));
    }

    #[inline]
    pub fn capture_stack_len(&self) -> usize {
        self.scratch
            .as_ref()
            .map(|scratch| scratch.capture_stack.len())
            .unwrap_or(0)
    }

    pub fn drain_captures_from(&mut self, start: usize) -> Vec<(Name, Var)> {
        self.scratch
            .as_mut()
            .map(|scratch| scratch.capture_stack.drain(start..).collect())
            .unwrap_or_default()
    }

    pub fn set_scratch_stacks(
        &mut self,
        catch_stack: Vec<(CatchType, Label)>,
        finally_stack: Vec<FinallyReason>,
        capture_stack: Vec<(Name, Var)>,
    ) {
        if catch_stack.is_empty() && finally_stack.is_empty() && capture_stack.is_empty() {
            self.scratch = None;
            return;
        }

        self.scratch = Some(Box::new(FrameScratch {
            catch_stack: catch_stack.into(),
            finally_stack,
            capture_stack,
        }));
    }

    pub fn set_gvar(&mut self, gname: GlobalName, value: Var) {
        let pos = gname as usize;
        self.environment.set_scope0(pos, value);
    }

    pub fn get_gvar(&self, gname: GlobalName) -> Option<&Var> {
        if let Some(v) = self.environment.get_scope0(gname as usize) {
            return Some(v);
        }

        match gname {
            GlobalName::dobj | GlobalName::iobj => Some(&PARSE_NOTHING),
            GlobalName::argstr
            | GlobalName::dobjstr
            | GlobalName::prepstr
            | GlobalName::iobjstr => Some(&PARSE_EMPTY_STR),
            _ => None,
        }
    }

    #[inline(always)]
    pub fn set_variable(&mut self, id: &Name, v: Var) {
        // This is a "trust us we know what we're doing" use of the explicit offset without check
        // into the names list like we did before. If the compiler produces garbage, it gets what
        // it deserves.
        debug_assert_ne!(v.type_code(), TYPE_NONE, "Setting variable to TYPE_NONE");
        let offset = id.0 as usize;
        if id.1 == 0 {
            self.environment.set_scope0(offset, v);
            return;
        }

        self.environment.set(id.1 as usize, offset, v);
    }

    /// Return the value of a local variable.
    #[inline(always)]
    pub fn get_env(&self, id: &Name) -> Option<&Var> {
        let scope_idx = id.1 as usize;
        let var_idx = id.0 as usize;

        if scope_idx == 0 {
            if let Some(v) = self.environment.get_scope0(var_idx) {
                return Some(v);
            }
        } else {
            return self.environment.get(scope_idx, var_idx);
        }

        match GlobalName::from_repr(var_idx) {
            Some(GlobalName::dobj) | Some(GlobalName::iobj) => Some(&PARSE_NOTHING),
            Some(GlobalName::argstr)
            | Some(GlobalName::dobjstr)
            | Some(GlobalName::prepstr)
            | Some(GlobalName::iobjstr) => Some(&PARSE_EMPTY_STR),
            _ => None,
        }
    }

    pub fn switch_to_fork_vector(&mut self, fork_vector: Offset) {
        let max_stack = self.program_ref().fork_vector_max_stack(fork_vector);
        let max_scope_depth = self.program_ref().fork_vector_max_scope_depth(fork_vector);
        self.pc_type = PcType::ForkVector(fork_vector);
        self.pc = 0;
        self.valstack.reserve(max_stack);
        self.scope_stack.reserve(max_scope_depth);
    }

    pub fn lookahead_ref(&self) -> Option<&Op> {
        let program = self.resolved_program();
        match self.pc_type {
            PcType::Main => program.main_vector().get(self.pc as usize),
            PcType::ForkVector(fork_vector) => {
                program.fork_vector(fork_vector).get(self.pc as usize)
            }
            PcType::Lambda(lambda_offset) => program
                .lambda_program(lambda_offset)
                .main_vector()
                .get(self.pc as usize),
        }
    }

    /// In a !d verb a failed setter leaves its original base on the stack, with
    /// the error about to be pushed in place of the assignment result.
    pub(crate) fn skip_failed_assignment_writes(&mut self) {
        // generate_assign emits consecutive setters from the innermost target
        // outwards. Offset 1 reserves the expression result above the operands.
        fn write_width(op: &Op) -> Option<usize> {
            match op {
                Op::IndexSetAt(Offset(1))
                | Op::PutPropAt {
                    offset: Offset(1), ..
                } => Some(2),
                Op::RangeSetAt(Offset(1)) => Some(3),
                _ => None,
            }
        }

        let ops = self.opcodes();
        let mut next = usize::from(self.pc);
        if next == 0 || ops.get(next - 1).and_then(write_width).is_none() {
            return;
        }

        // For each skipped write discard the inner value and key (or bounds),
        // exposing the original outer base.
        let mut keep = self.valstack.len();
        while let Some(width) = ops.get(next).and_then(write_width) {
            keep -= width;
            next += 1;
        }
        // Leave the final Swap and store to restore a local taken by PushClear.
        // If the slot is populated, a store could undo a write made by the RHS.
        let populated = match &ops[next..] {
            [Op::Swap, Op::PutPop(name), ..] => self.get_env(name).is_some(),
            [Op::Swap, Op::PutPopScope0Local(offset), ..] => {
                self.environment.get_scope0(usize::from(*offset)).is_some()
            }
            _ => false,
        };
        if populated {
            keep -= 1;
            next += 2;
        }
        self.valstack.truncate(keep);
        self.pc = next as u16;
    }

    pub fn skip(&mut self) {
        self.pc += 1;
    }

    #[inline(always)]
    pub fn pop(&mut self) -> Var {
        self.valstack
            .pop()
            .unwrap_or_else(|| panic!("stack underflow @ PC: {}", self.pc))
    }

    #[inline(always)]
    pub fn push(&mut self, v: Var) {
        self.valstack.push(v)
    }

    #[inline(always)]
    pub fn peek_top(&self) -> &Var {
        self.valstack.last().expect("stack underflow")
    }

    #[inline(always)]
    pub fn peek_top_mut(&mut self) -> &mut Var {
        self.valstack.last_mut().expect("stack underflow")
    }

    pub fn peek_abs(&self, amt: usize) -> &Var {
        &self.valstack[amt]
    }

    pub fn peek2(&self) -> (&Var, &Var) {
        let l = self.valstack.len();
        let (a, b) = (&self.valstack[l - 1], &self.valstack[l - 2]);
        (a, b)
    }

    #[inline(always)]
    pub fn poke(&mut self, amt: usize, v: Var) {
        let l = self.valstack.len();
        self.valstack[l - amt - 1] = v;
    }

    pub fn label_position(&self, label_id: Label) -> u16 {
        self.resolved_program().jump_label(label_id).position.0
    }

    pub fn jump(&mut self, label_id: &Label) {
        let position = self.label_position(*label_id);

        self.pc = position;
        // Pop all scopes that the jump target is outside of
        while let Some(scope) = self.scope_stack.last() {
            // If jump target is within the scope range, keep the scope
            if self.pc >= scope.start_pos && self.pc < scope.end_pos {
                break;
            }

            // Jump target is outside scope range - pop it
            self.discard_scope();
        }
    }

    #[inline]
    fn push_scope_record(
        &mut self,
        kind: ScopeKind,
        payload: u16,
        valstack_pos: u16,
        start_pos: u16,
        end_pos: u16,
        environment: bool,
    ) {
        self.scope_stack.push(Scope {
            kind,
            payload,
            valstack_pos,
            start_pos,
            end_pos,
            environment,
        });
    }

    fn push_scope_type_record(
        &mut self,
        scope: ScopeType,
        valstack_pos: u16,
        start_pos: u16,
        end_pos: u16,
        environment: bool,
    ) {
        match scope {
            ScopeType::TryFinally(label) => {
                self.push_scope_record(
                    ScopeKind::TryFinally,
                    label.0,
                    valstack_pos,
                    start_pos,
                    end_pos,
                    environment,
                );
            }
            ScopeType::TryCatch(catches) => {
                let payload = Self::narrow_u16(self.scope_payloads.len());
                self.scope_payloads.push(ScopePayload::TryCatch(catches));
                self.push_scope_record(
                    ScopeKind::TryCatch,
                    payload,
                    valstack_pos,
                    start_pos,
                    end_pos,
                    environment,
                );
            }
            ScopeType::If => self.push_scope_record(
                ScopeKind::If,
                0,
                valstack_pos,
                start_pos,
                end_pos,
                environment,
            ),
            ScopeType::Eif => self.push_scope_record(
                ScopeKind::Eif,
                0,
                valstack_pos,
                start_pos,
                end_pos,
                environment,
            ),
            ScopeType::While => self.push_scope_record(
                ScopeKind::While,
                0,
                valstack_pos,
                start_pos,
                end_pos,
                environment,
            ),
            ScopeType::For => self.push_scope_record(
                ScopeKind::For,
                0,
                valstack_pos,
                start_pos,
                end_pos,
                environment,
            ),
            ScopeType::ForSequence {
                sequence,
                current_index,
                current_key,
                value_bind,
                key_bind,
                end_label,
            } => {
                let payload = Self::narrow_u16(self.scope_payloads.len());
                self.scope_payloads
                    .push(ScopePayload::ForSequence(ForSequenceScope {
                        sequence,
                        current_index,
                        current_key,
                        value_bind,
                        key_bind,
                        end_label,
                    }));
                self.push_scope_record(
                    ScopeKind::ForSequence,
                    payload,
                    valstack_pos,
                    start_pos,
                    end_pos,
                    environment,
                );
            }
            ScopeType::ForRangeInt {
                current,
                end,
                loop_variable,
                end_label,
            } => {
                let payload = Self::narrow_u16(self.scope_payloads.len());
                self.scope_payloads
                    .push(ScopePayload::ForRange(ForRangeScope::Int {
                        current,
                        end,
                        loop_variable,
                        end_label,
                    }));
                self.push_scope_record(
                    ScopeKind::ForRange,
                    payload,
                    valstack_pos,
                    start_pos,
                    end_pos,
                    environment,
                );
            }
            ScopeType::ForRangeFloat {
                current_bits,
                end_bits,
                loop_variable,
                end_label,
            } => {
                let payload = Self::narrow_u16(self.scope_payloads.len());
                self.scope_payloads
                    .push(ScopePayload::ForRange(ForRangeScope::Float {
                        current_bits,
                        end_bits,
                        loop_variable,
                        end_label,
                    }));
                self.push_scope_record(
                    ScopeKind::ForRange,
                    payload,
                    valstack_pos,
                    start_pos,
                    end_pos,
                    environment,
                );
            }
            ScopeType::ForRangeObj {
                current,
                end,
                loop_variable,
                end_label,
            } => {
                let payload = Self::narrow_u16(self.scope_payloads.len());
                self.scope_payloads
                    .push(ScopePayload::ForRange(ForRangeScope::Obj {
                        current,
                        end,
                        loop_variable,
                        end_label,
                    }));
                self.push_scope_record(
                    ScopeKind::ForRange,
                    payload,
                    valstack_pos,
                    start_pos,
                    end_pos,
                    environment,
                );
            }
            ScopeType::Block => self.push_scope_record(
                ScopeKind::Block,
                0,
                valstack_pos,
                start_pos,
                end_pos,
                environment,
            ),
            ScopeType::Comprehension => self.push_scope_record(
                ScopeKind::Comprehension,
                0,
                valstack_pos,
                start_pos,
                end_pos,
                environment,
            ),
        }
    }

    pub fn scope_type(&self, scope: &Scope) -> ScopeType {
        match scope.kind {
            ScopeKind::TryFinally => ScopeType::TryFinally(Label(scope.payload)),
            ScopeKind::LiteralCatch | ScopeKind::TryCatch => ScopeType::TryCatch(
                self.try_catches_for_scope(scope)
                    .expect("missing catch handlers")
                    .iter()
                    .cloned()
                    .collect(),
            ),
            ScopeKind::AnyCatch => ScopeType::TryCatch(
                std::iter::once((CatchType::Any, Label(scope.payload))).collect(),
            ),
            ScopeKind::ListCatch => {
                let (codes, label) = self.catch_list(scope);
                let errors = catch_list_errors(codes).cloned().collect();
                ScopeType::TryCatch(std::iter::once((CatchType::Errors(errors), label)).collect())
            }
            ScopeKind::If => ScopeType::If,
            ScopeKind::Eif => ScopeType::Eif,
            ScopeKind::While => ScopeType::While,
            ScopeKind::For => ScopeType::For,
            ScopeKind::ForSequence => {
                let ScopePayload::ForSequence(payload) =
                    &self.scope_payloads[scope.payload as usize]
                else {
                    panic!("for-sequence scope referenced non-sequence payload");
                };
                ScopeType::ForSequence {
                    sequence: payload.sequence.clone(),
                    current_index: payload.current_index,
                    current_key: payload.current_key.clone(),
                    value_bind: payload.value_bind,
                    key_bind: payload.key_bind,
                    end_label: payload.end_label,
                }
            }
            ScopeKind::ForRange => {
                let ScopePayload::ForRange(payload) = &self.scope_payloads[scope.payload as usize]
                else {
                    panic!("for-range scope referenced non-range payload");
                };
                match payload {
                    ForRangeScope::Int {
                        current,
                        end,
                        loop_variable,
                        end_label,
                    } => ScopeType::ForRangeInt {
                        current: *current,
                        end: *end,
                        loop_variable: *loop_variable,
                        end_label: *end_label,
                    },
                    ForRangeScope::Float {
                        current_bits,
                        end_bits,
                        loop_variable,
                        end_label,
                    } => ScopeType::ForRangeFloat {
                        current_bits: *current_bits,
                        end_bits: *end_bits,
                        loop_variable: *loop_variable,
                        end_label: *end_label,
                    },
                    ForRangeScope::Obj {
                        current,
                        end,
                        loop_variable,
                        end_label,
                    } => ScopeType::ForRangeObj {
                        current: *current,
                        end: *end,
                        loop_variable: *loop_variable,
                        end_label: *end_label,
                    },
                }
            }
            ScopeKind::Block => ScopeType::Block,
            ScopeKind::Comprehension => ScopeType::Comprehension,
        }
    }

    pub(crate) fn catch_label(&self, scope: &Scope, error: &Error) -> Option<Label> {
        if scope.kind == ScopeKind::AnyCatch {
            return Some(Label(scope.payload));
        }
        if scope.kind == ScopeKind::ListCatch {
            let (codes, label) = self.catch_list(scope);
            return catch_list_errors(codes)
                .any(|code| code.err_type() == error.err_type())
                .then_some(label);
        }
        self.try_catches_for_scope(scope)?
            .iter()
            .find_map(|(catch, label)| catch.matches(error).then_some(*label))
    }

    fn catch_list(&self, scope: &Scope) -> (&Var, Label) {
        let ScopePayload::CatchList { codes, label } = &self.scope_payloads[scope.payload as usize]
        else {
            panic!("list catch scope referenced another payload");
        };
        (codes, *label)
    }

    pub fn try_catches_for_scope(&self, scope: &Scope) -> Option<&[(CatchType, Label)]> {
        if scope.kind == ScopeKind::LiteralCatch {
            let arm = self.program_ref().0.literal_catches.arm(scope.payload);
            return Some(std::slice::from_ref(&arm.handler));
        }
        if scope.kind != ScopeKind::TryCatch {
            return None;
        }
        let ScopePayload::TryCatch(catches) = &self.scope_payloads[scope.payload as usize] else {
            panic!("try/catch scope referenced non-catch payload");
        };
        Some(catches)
    }

    pub fn restore_scope(
        &mut self,
        scope: ScopeType,
        valstack_pos: u16,
        start_pos: u16,
        end_pos: u16,
        environment: bool,
    ) {
        self.push_scope_type_record(scope, valstack_pos, start_pos, end_pos, environment);
    }

    /// Enter a new lexical scope and/or try/catch handling block.
    pub fn push_scope(&mut self, scope: ScopeType, scope_width: u16, end_label: &Label) {
        let end_pos = self.resolved_program().jump_label(*end_label).position.0;
        let start_pos = self.pc;
        self.push_scope_type_record(
            scope,
            Self::narrow_u16(self.valstack.len()),
            start_pos,
            end_pos,
            true,
        );
        self.environment.push_scope(scope_width as usize);
    }

    /// Enter a scope which does not restrict stack of environment size, purely for catch expressions
    /// The scope is just used for unwinding to the catch handler purposes.
    pub fn push_non_var_scope(&mut self, scope: ScopeType, end_label: &Label) {
        let end_pos = self.resolved_program().jump_label(*end_label).position.0;
        let start_pos = self.pc;
        self.push_scope_type_record(
            scope,
            Self::narrow_u16(self.valstack.len()),
            start_pos,
            end_pos,
            false,
        );
    }

    /// Enter a single-arm guard of the given kind, whose payload is already in place. `width` is
    /// the environment width of a `try` statement.
    pub(crate) fn push_static_catch(
        &mut self,
        kind: ScopeKind,
        payload: u16,
        end_label: Label,
        width: Option<u16>,
    ) {
        self.push_scope_record(
            kind,
            payload,
            Self::narrow_u16(self.valstack.len()),
            self.pc,
            self.label_position(end_label),
            width.is_some(),
        );
        if let Some(width) = width {
            self.environment.push_scope(usize::from(width));
        }
    }

    /// Enter a single-arm guard whose error codes are the list value `codes`. `width` is the
    /// environment width of a `try` statement.
    pub(crate) fn push_list_catch(
        &mut self,
        codes: Var,
        label: Label,
        end_label: Label,
        width: Option<u16>,
    ) {
        let payload = Self::narrow_u16(self.scope_payloads.len());
        self.scope_payloads
            .push(ScopePayload::CatchList { codes, label });
        self.push_static_catch(ScopeKind::ListCatch, payload, end_label, width);
    }

    pub(crate) fn discard_scope(&mut self) -> Option<ScopeKind> {
        let scope = self.scope_stack.pop()?;
        if scope.environment {
            self.environment.pop_scope();
        }
        self.valstack.truncate(scope.valstack_pos as usize);
        if matches!(
            scope.kind,
            ScopeKind::TryCatch
                | ScopeKind::ListCatch
                | ScopeKind::ForRange
                | ScopeKind::ForSequence
        ) {
            debug_assert_eq!(usize::from(scope.payload) + 1, self.scope_payloads.len());
            self.scope_payloads.pop().expect("missing scope payload");
        }
        Some(scope.kind)
    }

    /// Enter a ForSequence scope that holds iteration state
    pub fn push_for_sequence_scope(
        &mut self,
        sequence: Var,
        value_bind: Name,
        key_bind: Option<Name>,
        end_label: &Label,
        environment_width: u16,
    ) {
        let end_pos = self.resolved_program().jump_label(*end_label).position.0;
        let start_pos = self.pc;
        let payload = Self::narrow_u16(self.scope_payloads.len());
        self.scope_payloads
            .push(ScopePayload::ForSequence(ForSequenceScope {
                sequence,
                current_index: 0,
                current_key: None,
                value_bind,
                key_bind,
                end_label: *end_label,
            }));
        self.scope_stack.push(Scope {
            kind: ScopeKind::ForSequence,
            payload,
            valstack_pos: Self::narrow_u16(self.valstack.len()),
            start_pos,
            end_pos,
            environment: true,
        });
        self.environment.push_scope(environment_width as usize);
    }

    /// Get the current ForSequence scope for iteration
    pub fn get_for_sequence_scope_mut(&mut self) -> Option<&mut ForSequenceScope> {
        let payload = self
            .scope_stack
            .iter()
            .rev()
            .find(|scope| scope.kind == ScopeKind::ForSequence)?
            .payload;
        let ScopePayload::ForSequence(scope) = self.scope_payloads.get_mut(payload as usize)?
        else {
            panic!("for-sequence scope referenced non-sequence payload");
        };
        Some(scope)
    }

    /// Enter a ForRange scope that holds iteration state
    pub fn push_for_range_scope(
        &mut self,
        scope_type: ScopeType,
        end_label: &Label,
        environment_width: u16,
    ) {
        let range_scope = match scope_type {
            ScopeType::ForRangeInt {
                current,
                end,
                loop_variable,
                end_label,
            } => ForRangeScope::Int {
                current,
                end,
                loop_variable,
                end_label,
            },
            ScopeType::ForRangeFloat {
                current_bits,
                end_bits,
                loop_variable,
                end_label,
            } => ForRangeScope::Float {
                current_bits,
                end_bits,
                loop_variable,
                end_label,
            },
            ScopeType::ForRangeObj {
                current,
                end,
                loop_variable,
                end_label,
            } => ForRangeScope::Obj {
                current,
                end,
                loop_variable,
                end_label,
            },
            _ => panic!("push_for_range_scope called with non-range scope"),
        };
        let end_pos = self.resolved_program().jump_label(*end_label).position.0;
        let start_pos = self.pc;
        let payload = Self::narrow_u16(self.scope_payloads.len());
        self.scope_payloads
            .push(ScopePayload::ForRange(range_scope));
        self.scope_stack.push(Scope {
            kind: ScopeKind::ForRange,
            payload,
            valstack_pos: Self::narrow_u16(self.valstack.len()),
            start_pos,
            end_pos,
            environment: true,
        });
        self.environment.push_scope(environment_width as usize);
    }

    /// Get the current ForRange scope for iteration
    pub fn get_for_range_scope_mut(&mut self) -> Option<&mut ForRangeScope> {
        let payload = self
            .scope_stack
            .iter()
            .rev()
            .find(|scope| scope.kind == ScopeKind::ForRange)?
            .payload;
        let ScopePayload::ForRange(scope) = self.scope_payloads.get_mut(payload as usize)? else {
            panic!("for-range scope referenced non-range payload");
        };
        Some(scope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moor_compiler::{CompileOptions, compile};
    use moor_var::{Obj, v_empty_list, v_empty_str, v_none, v_obj};

    fn call_frame(program: Program) -> MooStackFrame {
        MooStackFrame::new_with_all_globals(
            program,
            v_obj(Obj::mk_id(1)),
            v_none(),
            v_none(),
            v_none(),
            v_empty_list(),
            v_empty_str(),
        )
    }

    #[test]
    fn call_frame_presizes_valstack_from_program_depth() {
        let program = compile("1 + 2;", CompileOptions::default()).unwrap();
        let expected = program.main_max_stack();
        let frame = call_frame(program);

        assert!(expected > 0);
        assert!(frame.valstack.capacity() >= expected);
    }

    #[test]
    fn cached_slot_frame_presizes_valstack_from_program_slot() {
        let program = compile("1 + 2;", CompileOptions::default()).unwrap();
        let expected = program.main_max_stack();
        let slot = ProgramSlot {
            // SAFETY: program remains alive until after the slot-backed frame is constructed.
            program_ptr: unsafe { CachedProgramPtr::from_program(&program) },
            global_width: program.var_names().global_width(),
            main_max_stack: expected,
            main_max_scope_depth: program.main_max_scope_depth(),
        };

        let frame = MooStackFrame::new_with_all_globals_from_slot(
            slot,
            v_obj(Obj::mk_id(1)),
            v_none(),
            v_none(),
            v_none(),
            v_empty_list(),
            v_empty_str(),
        );

        assert!(expected > 0);
        assert!(frame.valstack.capacity() >= expected);
    }

    #[test]
    fn fork_switch_reserves_valstack_for_fork_depth() {
        let program = compile(
            r#"
            fork (0)
                {1, 2, 3, 4};
            endfork
            "#,
            CompileOptions::default(),
        )
        .unwrap();
        let fork_offset = Offset(0);
        let fork_depth = program.fork_vector_max_stack(fork_offset);
        let mut frame = call_frame(program);

        assert!(fork_depth > frame.valstack.capacity());
        frame.switch_to_fork_vector(fork_offset);
        assert!(frame.valstack.capacity() >= fork_depth);
    }

    #[test]
    fn call_frame_presizes_scope_stack_from_program_depth() {
        let program = compile(
            r#"
            if (1)
                while (0)
                    1;
                endwhile
            endif
            "#,
            CompileOptions::default(),
        )
        .unwrap();
        let expected = program.main_max_scope_depth();
        let frame = call_frame(program);

        assert!(expected >= 2);
        assert!(frame.scope_stack.capacity() >= expected);
    }

    #[test]
    fn fork_switch_reserves_scope_stack_for_fork_depth() {
        let program = compile(
            r#"
            fork (0)
                if (1)
                    while (0)
                        1;
                    endwhile
                endif
            endfork
            "#,
            CompileOptions::default(),
        )
        .unwrap();
        let fork_offset = Offset(0);
        let fork_depth = program.fork_vector_max_scope_depth(fork_offset);
        let mut frame = call_frame(program);

        assert!(fork_depth > frame.scope_stack.capacity());
        frame.switch_to_fork_vector(fork_offset);
        assert!(frame.scope_stack.capacity() >= fork_depth);
    }
}
