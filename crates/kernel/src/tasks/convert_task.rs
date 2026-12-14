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

//! Conversion between kernel task types and FlatBuffer representations

use crate::{
    tasks::{
        TaskStart as KernelTaskStart,
        registry::{SuspendedTask as KernelSuspendedTask, WakeCondition as KernelWakeCondition},
        schedule_q::{
            CatchupPolicy, OverlapPolicy, RunningFiring, ScheduleEntry, ScheduleKind,
            ScheduleOptions,
        },
        task::Task as KernelTask,
        task::TaskState as KernelTaskState,
        task_program_cache::TaskProgramCache,
    },
    vm::{Fork, vm_host::VmHost as KernelVmHost},
};
use moor_common::{
    model::{CapabilityGrant, CapabilityGrants, TaskPermissions},
    util::{BitEnum, Instant, Timestamp},
};
use moor_compiler::{Label, Offset};
use moor_schema::{
    common as fb_common, convert as convert_schema,
    convert::{error_from_ref, var_from_db_flatbuffer_ref, var_to_db_flatbuffer, verbdef_from_ref},
    convert_program::{decode_stored_program_ref, encode_program_to_fb},
    program as fb_program, task as fb,
};
use moor_var::{
    NOTHING, Obj, Var,
    program::names::{GlobalName, Name},
    v_float, v_int, v_obj, v_str,
};
use moor_vm::{
    Activation as KernelActivation, BuiltinFrame as KernelBuiltinFrame,
    CatchType as KernelCatchType, ExecState as KernelExecState,
    FinallyReason as KernelFinallyReason, Frame as KernelFrame,
    MooStackFrame as KernelMooStackFrame, NativeFrame as KernelNativeFrame, PcType as KernelPcType,
    Scope as KernelScope, ScopeType as KernelScopeType,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum TaskConversionError {
    #[error("Failed to decode FlatBuffer: {0}")]
    DecodingError(String),

    #[error("Failed to encode to FlatBuffer: {0}")]
    EncodingError(String),

    #[error("Var conversion error: {0}")]
    VarError(String),

    #[error("Program conversion error: {0}")]
    ProgramError(String),
}

impl From<moor_schema::convert::VarConversionError> for TaskConversionError {
    fn from(e: moor_schema::convert::VarConversionError) -> Self {
        TaskConversionError::VarError(e.to_string())
    }
}

const CURRENT_TASK_VERSION: u16 = 1;

// ============================================================================
// Helper Functions for Common Types
// ============================================================================

fn name_to_stored(name: &Name) -> Result<fb_program::StoredName, TaskConversionError> {
    Ok(fb_program::StoredName {
        offset: name.0,
        scope_depth: name.1,
        scope_id: name.2,
    })
}

fn name_from_ref(stored: fb_program::StoredNameRef<'_>) -> Result<Name, TaskConversionError> {
    let offset = stored
        .offset()
        .map_err(|e| TaskConversionError::DecodingError(format!("offset: {e}")))?;
    let scope_depth = stored
        .scope_depth()
        .map_err(|e| TaskConversionError::DecodingError(format!("scope_depth: {e}")))?;
    let scope_id = stored
        .scope_id()
        .map_err(|e| TaskConversionError::DecodingError(format!("scope_id: {e}")))?;
    Ok(Name(offset, scope_depth, scope_id))
}

fn exception_to_flatbuffer(
    exception: &moor_common::tasks::Exception,
) -> Result<fb_common::Exception, TaskConversionError> {
    let fb_error = convert_schema::error_to_flatbuffer_struct(&exception.error)
        .map_err(|e| TaskConversionError::EncodingError(format!("Error encoding error: {e}")))?;

    let fb_stack: Result<Vec<_>, _> = exception.stack.iter().map(var_to_db_flatbuffer).collect();
    let fb_stack = fb_stack
        .map_err(|e| TaskConversionError::VarError(format!("Error encoding stack: {e}")))?;

    let fb_backtrace: Result<Vec<_>, _> = exception
        .backtrace
        .iter()
        .map(var_to_db_flatbuffer)
        .collect();
    let fb_backtrace = fb_backtrace
        .map_err(|e| TaskConversionError::VarError(format!("Error encoding backtrace: {e}")))?;

    Ok(fb_common::Exception {
        error: Box::new(fb_error),
        stack: fb_stack,
        backtrace: fb_backtrace,
    })
}

fn exception_from_ref(
    fb: fb_common::ExceptionRef<'_>,
) -> Result<moor_common::tasks::Exception, TaskConversionError> {
    let error_ref = fb
        .error()
        .map_err(|e| TaskConversionError::DecodingError(format!("error: {e}")))?;
    let error = error_from_ref(error_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("error: {e}")))?;

    let stack_vec = fb
        .stack()
        .map_err(|e| TaskConversionError::DecodingError(format!("stack: {e}")))?;
    let stack: Result<Vec<_>, TaskConversionError> = stack_vec
        .iter()
        .map(|v_result| {
            let v = v_result
                .map_err(|e| TaskConversionError::DecodingError(format!("stack item: {e}")))?;
            var_from_db_flatbuffer_ref(v)
                .map_err(|e| TaskConversionError::VarError(format!("stack item: {e}")))
        })
        .collect();
    let stack = stack?;

    let backtrace_vec = fb
        .backtrace()
        .map_err(|e| TaskConversionError::DecodingError(format!("backtrace: {e}")))?;
    let backtrace: Result<Vec<_>, TaskConversionError> = backtrace_vec
        .iter()
        .map(|v_result| {
            let v = v_result
                .map_err(|e| TaskConversionError::DecodingError(format!("backtrace item: {e}")))?;
            var_from_db_flatbuffer_ref(v)
                .map_err(|e| TaskConversionError::VarError(format!("backtrace item: {e}")))
        })
        .collect();
    let backtrace = backtrace?;

    Ok(moor_common::tasks::Exception {
        error,
        stack,
        backtrace,
    })
}

// ============================================================================
// WakeCondition Conversion
// ============================================================================

pub(crate) fn wake_condition_to_flatbuffer(
    wake: &KernelWakeCondition,
) -> Result<fb::WakeCondition, TaskConversionError> {
    use fb::{WakeConditionUnion::*, *};
    use moor_common::util::Instant;

    let condition = match wake {
        KernelWakeCondition::Time(t) => {
            // Convert Instant to absolute epoch time for storage
            let now_system = SystemTime::now();
            let now_instant = Instant::now();

            let epoch_time = if *t >= now_instant {
                // Future time - add the difference
                let time_diff = t.duration_since(now_instant);
                now_system + time_diff
            } else {
                // Past time - subtract the difference (but don't go before epoch)
                let time_diff = now_instant.duration_since(*t);
                now_system.checked_sub(time_diff).unwrap_or(UNIX_EPOCH)
            };

            let time_since_epoch = epoch_time
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::ZERO);
            let nanos = time_since_epoch.as_nanos() as u64;

            WakeTime(Box::new(fb::WakeTime { nanos }))
        }
        KernelWakeCondition::Never => WakeNever(Box::new(fb::WakeNever {})),
        KernelWakeCondition::Input(uuid) => {
            let uuid_bytes = uuid.as_bytes();
            WakeInput(Box::new(fb::WakeInput {
                uuid: Box::new(fb_common::Uuid {
                    data: uuid_bytes.to_vec(),
                }),
            }))
        }
        KernelWakeCondition::Immediate(return_value) => {
            let return_value_fb = if let Some(val) = return_value {
                Some(Box::new(var_to_db_flatbuffer(val)?))
            } else {
                None
            };
            WakeImmediate(Box::new(fb::WakeImmediate {
                return_value: return_value_fb,
            }))
        }
        KernelWakeCondition::Task(task_id) => WakeTask(Box::new(fb::WakeTask {
            task_id: *task_id as u64,
        })),
        KernelWakeCondition::Worker(uuid) => {
            let uuid_bytes = uuid.as_bytes();
            WakeWorker(Box::new(fb::WakeWorker {
                uuid: Box::new(fb_common::Uuid {
                    data: uuid_bytes.to_vec(),
                }),
            }))
        }
        KernelWakeCondition::GCComplete => WakeGcComplete(Box::new(fb::WakeGcComplete {})),
        KernelWakeCondition::TaskMessage(t) => {
            // Convert Instant to absolute epoch time for storage (same pattern as Time)
            let now_system = SystemTime::now();
            let now_instant = Instant::now();

            let epoch_time = if *t >= now_instant {
                let time_diff = t.duration_since(now_instant);
                now_system + time_diff
            } else {
                let time_diff = now_instant.duration_since(*t);
                now_system.checked_sub(time_diff).unwrap_or(UNIX_EPOCH)
            };

            let time_since_epoch = epoch_time
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::ZERO);
            let nanos = time_since_epoch.as_nanos() as u64;

            WakeTaskMessage(Box::new(fb::WakeTaskMessage {
                deadline_nanos: nanos,
            }))
        }
        KernelWakeCondition::Retry(_) => {
            // Retry tasks are transient and should never be persisted
            return Err(TaskConversionError::EncodingError(
                "Retry wake condition should not be serialized".to_string(),
            ));
        }
        KernelWakeCondition::Checkpoint(_) => {
            return Err(TaskConversionError::EncodingError(
                "Checkpoint wake condition should not be serialized".to_string(),
            ));
        }
        KernelWakeCondition::StorageCompaction(_) => {
            return Err(TaskConversionError::EncodingError(
                "Storage compaction wake condition should not be serialized".to_string(),
            ));
        }
    };

    Ok(WakeCondition { condition })
}

pub(crate) fn wake_condition_from_ref(
    fb: fb::WakeConditionRef<'_>,
) -> Result<KernelWakeCondition, TaskConversionError> {
    use fb::WakeConditionUnionRef;
    use moor_common::util::Instant;

    let condition = fb
        .condition()
        .map_err(|e| TaskConversionError::DecodingError(format!("condition: {e}")))?;

    match condition {
        WakeConditionUnionRef::WakeTime(wt) => {
            let nanos = wt
                .nanos()
                .map_err(|e| TaskConversionError::DecodingError(format!("nanos: {e}")))?;
            let epoch_duration = Duration::from_nanos(nanos);
            let epoch_time = UNIX_EPOCH + epoch_duration;

            let now_system = SystemTime::now();
            let now_instant = Instant::now();

            let wake_instant = if epoch_time >= now_system {
                let time_diff = epoch_time
                    .duration_since(now_system)
                    .unwrap_or(Duration::ZERO);
                now_instant + time_diff
            } else {
                let time_diff = now_system
                    .duration_since(epoch_time)
                    .unwrap_or(Duration::ZERO);
                now_instant.checked_sub(time_diff).unwrap_or(now_instant)
            };

            Ok(KernelWakeCondition::Time(wake_instant))
        }
        WakeConditionUnionRef::WakeNever(_) => Ok(KernelWakeCondition::Never),
        WakeConditionUnionRef::WakeInput(wi) => {
            let uuid_ref = wi
                .uuid()
                .map_err(|e| TaskConversionError::DecodingError(format!("uuid: {e}")))?;
            let data = uuid_ref
                .data()
                .map_err(|e| TaskConversionError::DecodingError(format!("uuid data: {e}")))?;
            let uuid_bytes: [u8; 16] = data.try_into().map_err(|_| {
                TaskConversionError::DecodingError("Invalid UUID bytes".to_string())
            })?;
            let uuid = uuid::Uuid::from_bytes(uuid_bytes);
            Ok(KernelWakeCondition::Input(uuid))
        }
        WakeConditionUnionRef::WakeImmediate(wi) => {
            let return_value = match wi.return_value() {
                Ok(Some(rv)) => Some(var_from_db_flatbuffer_ref(rv)?),
                Ok(None) => None,
                Err(e) => {
                    return Err(TaskConversionError::DecodingError(format!(
                        "return_value: {e}"
                    )));
                }
            };
            Ok(KernelWakeCondition::Immediate(return_value))
        }
        WakeConditionUnionRef::WakeTask(wt) => {
            let task_id = wt
                .task_id()
                .map_err(|e| TaskConversionError::DecodingError(format!("task_id: {e}")))?;
            Ok(KernelWakeCondition::Task(task_id as usize))
        }
        WakeConditionUnionRef::WakeWorker(ww) => {
            let uuid_ref = ww
                .uuid()
                .map_err(|e| TaskConversionError::DecodingError(format!("uuid: {e}")))?;
            let data = uuid_ref
                .data()
                .map_err(|e| TaskConversionError::DecodingError(format!("uuid data: {e}")))?;
            let uuid_bytes: [u8; 16] = data.try_into().map_err(|_| {
                TaskConversionError::DecodingError("Invalid UUID bytes".to_string())
            })?;
            let uuid = uuid::Uuid::from_bytes(uuid_bytes);
            Ok(KernelWakeCondition::Worker(uuid))
        }
        WakeConditionUnionRef::WakeGcComplete(_) => Ok(KernelWakeCondition::GCComplete),
        WakeConditionUnionRef::WakeTaskMessage(wtm) => {
            let nanos = wtm
                .deadline_nanos()
                .map_err(|e| TaskConversionError::DecodingError(format!("deadline_nanos: {e}")))?;
            let epoch_duration = Duration::from_nanos(nanos);
            let epoch_time = UNIX_EPOCH + epoch_duration;

            let now_system = SystemTime::now();
            let now_instant = Instant::now();

            let wake_instant = if epoch_time >= now_system {
                let time_diff = epoch_time
                    .duration_since(now_system)
                    .unwrap_or(Duration::ZERO);
                now_instant + time_diff
            } else {
                let time_diff = now_system
                    .duration_since(epoch_time)
                    .unwrap_or(Duration::ZERO);
                now_instant.checked_sub(time_diff).unwrap_or(now_instant)
            };

            Ok(KernelWakeCondition::TaskMessage(wake_instant))
        }
    }
}

// ============================================================================
// AbortLimitReason Conversion
// ============================================================================

// ============================================================================
// PcType Conversion
// ============================================================================

pub(crate) fn pc_type_to_flatbuffer(pc: &KernelPcType) -> Result<fb::PcType, TaskConversionError> {
    use fb::*;

    let pc_type = match pc {
        KernelPcType::Main => PcTypeUnion::PcMain(Box::new(PcMain {})),
        KernelPcType::ForkVector(offset) => PcTypeUnion::PcForkVector(Box::new(PcForkVector {
            offset: offset.0 as u64,
        })),
        KernelPcType::Lambda(offset) => PcTypeUnion::PcLambda(Box::new(PcLambda {
            offset: offset.0 as u64,
        })),
    };

    Ok(PcType { pc_type })
}

pub(crate) fn pc_type_from_ref(fb: fb::PcTypeRef<'_>) -> Result<KernelPcType, TaskConversionError> {
    use fb::PcTypeUnionRef;

    let pc_type = fb
        .pc_type()
        .map_err(|e| TaskConversionError::DecodingError(format!("pc_type: {e}")))?;

    match pc_type {
        PcTypeUnionRef::PcMain(_) => Ok(KernelPcType::Main),
        PcTypeUnionRef::PcForkVector(fv) => {
            let offset = fv
                .offset()
                .map_err(|e| TaskConversionError::DecodingError(format!("offset: {e}")))?;
            Ok(KernelPcType::ForkVector(Offset(offset as u16)))
        }
        PcTypeUnionRef::PcLambda(l) => {
            let offset = l
                .offset()
                .map_err(|e| TaskConversionError::DecodingError(format!("offset: {e}")))?;
            Ok(KernelPcType::Lambda(Offset(offset as u16)))
        }
    }
}

// ============================================================================
// CatchType Conversion
// ============================================================================

pub(crate) fn catch_type_to_flatbuffer(
    catch: &KernelCatchType,
) -> Result<fb::CatchType, TaskConversionError> {
    use fb::*;

    let codes: &[moor_var::Error] = match catch {
        KernelCatchType::Any => {
            return Ok(CatchType {
                catch_type: CatchTypeUnion::CatchAny(Box::new(CatchAny {})),
            });
        }
        KernelCatchType::Literal(codes) => codes,
        KernelCatchType::Errors(codes) => codes,
    };
    let errors = codes
        .iter()
        .map(convert_schema::error_to_flatbuffer_struct)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| TaskConversionError::EncodingError(format!("Error encoding errors: {e}")))?;
    Ok(CatchType {
        catch_type: CatchTypeUnion::CatchErrors(Box::new(CatchErrors { errors })),
    })
}

pub(crate) fn catch_type_from_ref(
    fb: fb::CatchTypeRef<'_>,
) -> Result<KernelCatchType, TaskConversionError> {
    use fb::CatchTypeUnionRef;

    let catch_type = fb
        .catch_type()
        .map_err(|e| TaskConversionError::DecodingError(format!("catch_type: {e}")))?;

    match catch_type {
        CatchTypeUnionRef::CatchAny(_) => Ok(KernelCatchType::Any),
        CatchTypeUnionRef::CatchErrors(ce) => {
            let errors_vec = ce
                .errors()
                .map_err(|e| TaskConversionError::DecodingError(format!("errors: {e}")))?;
            let errors: Result<Vec<_>, TaskConversionError> = errors_vec
                .iter()
                .map(|e_result| {
                    let e = e_result.map_err(|e| {
                        TaskConversionError::DecodingError(format!("error item: {e}"))
                    })?;
                    convert_schema::error_from_ref(e)
                        .map_err(|e| TaskConversionError::DecodingError(format!("error: {e}")))
                })
                .collect();
            Ok(KernelCatchType::Errors(errors?))
        }
    }
}

// ============================================================================
// FinallyReason Conversion
// ============================================================================

pub(crate) fn finally_reason_to_flatbuffer(
    reason: &KernelFinallyReason,
) -> Result<fb::FinallyReason, TaskConversionError> {
    use fb::*;

    let reason_union = match reason {
        KernelFinallyReason::Fallthrough => {
            FinallyReasonUnion::FinallyFallthrough(Box::new(FinallyFallthrough {}))
        }
        KernelFinallyReason::Raise(exception) => {
            let fb_exception = exception_to_flatbuffer(exception).map_err(|e| {
                TaskConversionError::EncodingError(format!("Error encoding exception: {e}"))
            })?;
            FinallyReasonUnion::FinallyRaise(Box::new(FinallyRaise {
                exception: Box::new(fb_exception),
            }))
        }
        KernelFinallyReason::Return(var) => {
            let fb_var = var_to_db_flatbuffer(var)
                .map_err(|e| TaskConversionError::VarError(format!("Error encoding var: {e}")))?;
            FinallyReasonUnion::FinallyReturn(Box::new(FinallyReturn {
                value: Box::new(fb_var),
            }))
        }
        KernelFinallyReason::Abort => FinallyReasonUnion::FinallyAbort(Box::new(FinallyAbort {})),
        KernelFinallyReason::Exit { stack, label } => {
            FinallyReasonUnion::FinallyExit(Box::new(FinallyExit {
                stack: stack.0 as u64,
                label: label.0,
            }))
        }
    };

    Ok(FinallyReason {
        reason: reason_union,
    })
}

pub(crate) fn finally_reason_from_ref(
    fb: fb::FinallyReasonRef<'_>,
) -> Result<KernelFinallyReason, TaskConversionError> {
    use fb::FinallyReasonUnionRef;

    let reason = fb
        .reason()
        .map_err(|e| TaskConversionError::DecodingError(format!("reason: {e}")))?;

    match reason {
        FinallyReasonUnionRef::FinallyFallthrough(_) => Ok(KernelFinallyReason::Fallthrough),
        FinallyReasonUnionRef::FinallyRaise(fr) => {
            let exception_ref = fr
                .exception()
                .map_err(|e| TaskConversionError::DecodingError(format!("exception: {e}")))?;
            let exception = convert_schema::exception_from_ref(exception_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("exception: {e}")))?;
            Ok(KernelFinallyReason::Raise(Box::new(exception)))
        }
        FinallyReasonUnionRef::FinallyReturn(fr) => {
            let value_ref = fr
                .value()
                .map_err(|e| TaskConversionError::DecodingError(format!("value: {e}")))?;
            let var = var_from_db_flatbuffer_ref(value_ref)?;
            Ok(KernelFinallyReason::Return(var))
        }
        FinallyReasonUnionRef::FinallyAbort(_) => Ok(KernelFinallyReason::Abort),
        FinallyReasonUnionRef::FinallyExit(fe) => {
            let stack = fe
                .stack()
                .map_err(|e| TaskConversionError::DecodingError(format!("stack: {e}")))?;
            let label = fe
                .label()
                .map_err(|e| TaskConversionError::DecodingError(format!("label: {e}")))?;
            Ok(KernelFinallyReason::Exit {
                stack: Offset(stack as u16),
                label: Label(label),
            })
        }
    }
}

// Helper: CatchHandler conversion
fn catch_handler_to_flatbuffer(
    catch_type: &KernelCatchType,
    label: &Label,
) -> Result<fb::CatchHandler, TaskConversionError> {
    Ok(fb::CatchHandler {
        catch_type: Box::new(catch_type_to_flatbuffer(catch_type)?),
        label: label.0,
    })
}

fn catch_handler_from_ref(
    fb: fb::CatchHandlerRef<'_>,
) -> Result<(KernelCatchType, Label), TaskConversionError> {
    let catch_type_ref = fb
        .catch_type()
        .map_err(|e| TaskConversionError::DecodingError(format!("catch_type: {e}")))?;
    let label = fb
        .label()
        .map_err(|e| TaskConversionError::DecodingError(format!("label: {e}")))?;
    Ok((catch_type_from_ref(catch_type_ref)?, Label(label)))
}

// ============================================================================
// ScopeType Conversion
// ============================================================================

pub(crate) fn scope_type_to_flatbuffer(
    scope: &KernelScopeType,
) -> Result<fb::ScopeType, TaskConversionError> {
    use fb::*;

    let scope_type = match scope {
        KernelScopeType::TryFinally(label) => {
            ScopeTypeUnion::ScopeTryFinally(Box::new(ScopeTryFinally { label: label.0 }))
        }
        KernelScopeType::TryCatch(handlers) => {
            let fb_handlers: Result<Vec<_>, _> = handlers
                .iter()
                .map(|(ct, l)| catch_handler_to_flatbuffer(ct, l))
                .collect();
            ScopeTypeUnion::ScopeTryCatch(Box::new(ScopeTryCatch {
                handlers: fb_handlers?,
            }))
        }
        KernelScopeType::If => ScopeTypeUnion::ScopeIf(Box::new(ScopeIf {})),
        KernelScopeType::Eif => ScopeTypeUnion::ScopeEif(Box::new(ScopeEif {})),
        KernelScopeType::While => ScopeTypeUnion::ScopeWhile(Box::new(ScopeWhile {})),
        KernelScopeType::For => ScopeTypeUnion::ScopeFor(Box::new(ScopeFor {})),
        KernelScopeType::ForSequence {
            sequence,
            current_index,
            current_key,
            value_bind,
            key_bind,
            end_label,
        } => {
            let fb_seq = var_to_db_flatbuffer(sequence).map_err(|e| {
                TaskConversionError::VarError(format!("Error encoding sequence: {e}"))
            })?;
            let fb_value_bind = name_to_stored(value_bind).map_err(|e| {
                TaskConversionError::ProgramError(format!("Error encoding value_bind: {e}"))
            })?;
            let fb_key_bind = key_bind
                .as_ref()
                .map(name_to_stored)
                .transpose()
                .map_err(|e| {
                    TaskConversionError::ProgramError(format!("Error encoding key_bind: {e}"))
                })?;
            let fb_current_key = current_key
                .as_ref()
                .map(var_to_db_flatbuffer)
                .transpose()
                .map_err(|e| {
                    TaskConversionError::VarError(format!("Error encoding current_key: {e}"))
                })?;

            ScopeTypeUnion::ScopeForSequence(Box::new(ScopeForSequence {
                sequence: Box::new(fb_seq),
                current_index: *current_index as u64,
                value_bind: Box::new(fb_value_bind),
                key_bind: fb_key_bind.map(Box::new),
                end_label: end_label.0,
                current_key: fb_current_key.map(Box::new),
            }))
        }
        KernelScopeType::ForRangeInt {
            current,
            end,
            loop_variable,
            end_label,
        } => {
            let current_value = v_int(*current);
            let end_value = v_int(*end);
            let fb_current = var_to_db_flatbuffer(&current_value).map_err(|e| {
                TaskConversionError::VarError(format!("Error encoding current_value: {e}"))
            })?;
            let fb_end = var_to_db_flatbuffer(&end_value).map_err(|e| {
                TaskConversionError::VarError(format!("Error encoding end_value: {e}"))
            })?;
            let fb_loop_var = name_to_stored(loop_variable).map_err(|e| {
                TaskConversionError::ProgramError(format!("Error encoding loop_variable: {e}"))
            })?;

            ScopeTypeUnion::ScopeForRange(Box::new(ScopeForRange {
                current_value: Box::new(fb_current),
                end_value: Box::new(fb_end),
                loop_variable: Box::new(fb_loop_var),
                end_label: end_label.0,
            }))
        }
        KernelScopeType::ForRangeFloat {
            current_bits,
            end_bits,
            loop_variable,
            end_label,
        } => {
            let current_value = v_float(f64::from_bits(*current_bits));
            let end_value = v_float(f64::from_bits(*end_bits));
            let fb_current = var_to_db_flatbuffer(&current_value).map_err(|e| {
                TaskConversionError::VarError(format!("Error encoding current_value: {e}"))
            })?;
            let fb_end = var_to_db_flatbuffer(&end_value).map_err(|e| {
                TaskConversionError::VarError(format!("Error encoding end_value: {e}"))
            })?;
            let fb_loop_var = name_to_stored(loop_variable).map_err(|e| {
                TaskConversionError::ProgramError(format!("Error encoding loop_variable: {e}"))
            })?;

            ScopeTypeUnion::ScopeForRange(Box::new(ScopeForRange {
                current_value: Box::new(fb_current),
                end_value: Box::new(fb_end),
                loop_variable: Box::new(fb_loop_var),
                end_label: end_label.0,
            }))
        }
        KernelScopeType::ForRangeObj {
            current,
            end,
            loop_variable,
            end_label,
        } => {
            let current_value = v_obj(Obj::mk_id(*current));
            let end_value = v_obj(Obj::mk_id(*end));
            let fb_current = var_to_db_flatbuffer(&current_value).map_err(|e| {
                TaskConversionError::VarError(format!("Error encoding current_value: {e}"))
            })?;
            let fb_end = var_to_db_flatbuffer(&end_value).map_err(|e| {
                TaskConversionError::VarError(format!("Error encoding end_value: {e}"))
            })?;
            let fb_loop_var = name_to_stored(loop_variable).map_err(|e| {
                TaskConversionError::ProgramError(format!("Error encoding loop_variable: {e}"))
            })?;

            ScopeTypeUnion::ScopeForRange(Box::new(ScopeForRange {
                current_value: Box::new(fb_current),
                end_value: Box::new(fb_end),
                loop_variable: Box::new(fb_loop_var),
                end_label: end_label.0,
            }))
        }
        KernelScopeType::Block => ScopeTypeUnion::ScopeBlock(Box::new(ScopeBlock {})),
        KernelScopeType::Comprehension => {
            ScopeTypeUnion::ScopeComprehension(Box::new(ScopeComprehension {}))
        }
    };

    Ok(ScopeType { scope_type })
}

fn decode_for_range_scope(
    current_value: Var,
    end_value: Var,
    loop_variable: Name,
    end_label: Label,
) -> Result<KernelScopeType, TaskConversionError> {
    if let (Some(current), Some(end)) = (current_value.as_integer(), end_value.as_integer()) {
        return Ok(KernelScopeType::ForRangeInt {
            current,
            end,
            loop_variable,
            end_label,
        });
    }

    if let (Some(current), Some(end)) = (current_value.as_float(), end_value.as_float()) {
        return Ok(KernelScopeType::ForRangeFloat {
            current_bits: current.to_bits(),
            end_bits: end.to_bits(),
            loop_variable,
            end_label,
        });
    }

    if let (Some(current), Some(end)) = (current_value.as_object(), end_value.as_object())
        && current.is_oid()
        && end.is_oid()
    {
        return Ok(KernelScopeType::ForRangeObj {
            current: current.id().0,
            end: end.id().0,
            loop_variable,
            end_label,
        });
    }

    Err(TaskConversionError::DecodingError(
        "for-range scope has invalid current/end values".to_string(),
    ))
}

pub(crate) fn scope_type_from_ref(
    fb: fb::ScopeTypeRef<'_>,
) -> Result<KernelScopeType, TaskConversionError> {
    use fb::ScopeTypeUnionRef;

    let scope_type = fb
        .scope_type()
        .map_err(|e| TaskConversionError::DecodingError(format!("scope_type: {e}")))?;

    match scope_type {
        ScopeTypeUnionRef::ScopeTryFinally(stf) => {
            let label = stf
                .label()
                .map_err(|e| TaskConversionError::DecodingError(format!("label: {e}")))?;
            Ok(KernelScopeType::TryFinally(Label(label)))
        }
        ScopeTypeUnionRef::ScopeTryCatch(stc) => {
            let handlers_vec = stc
                .handlers()
                .map_err(|e| TaskConversionError::DecodingError(format!("handlers: {e}")))?;
            let handlers: Result<Vec<_>, TaskConversionError> = handlers_vec
                .iter()
                .map(|h_result| {
                    let h = h_result
                        .map_err(|e| TaskConversionError::DecodingError(format!("handler: {e}")))?;
                    catch_handler_from_ref(h)
                })
                .collect();
            Ok(KernelScopeType::TryCatch(handlers?.into()))
        }
        ScopeTypeUnionRef::ScopeIf(_) => Ok(KernelScopeType::If),
        ScopeTypeUnionRef::ScopeEif(_) => Ok(KernelScopeType::Eif),
        ScopeTypeUnionRef::ScopeWhile(_) => Ok(KernelScopeType::While),
        ScopeTypeUnionRef::ScopeFor(_) => Ok(KernelScopeType::For),
        ScopeTypeUnionRef::ScopeForSequence(sfs) => {
            let sequence_ref = sfs
                .sequence()
                .map_err(|e| TaskConversionError::DecodingError(format!("sequence: {e}")))?;
            let sequence = var_from_db_flatbuffer_ref(sequence_ref)?;

            let value_bind_ref = sfs
                .value_bind()
                .map_err(|e| TaskConversionError::DecodingError(format!("value_bind: {e}")))?;
            let value_bind = name_from_ref(value_bind_ref)?;

            let key_bind = match sfs.key_bind() {
                Ok(Some(kb)) => Some(name_from_ref(kb)?),
                Ok(None) => None,
                Err(e) => {
                    return Err(TaskConversionError::DecodingError(format!("key_bind: {e}")));
                }
            };

            let current_key = match sfs.current_key() {
                Ok(Some(ck)) => Some(var_from_db_flatbuffer_ref(ck)?),
                Ok(None) => None,
                Err(e) => {
                    return Err(TaskConversionError::DecodingError(format!(
                        "current_key: {e}"
                    )));
                }
            };

            let current_index = sfs
                .current_index()
                .map_err(|e| TaskConversionError::DecodingError(format!("current_index: {e}")))?;
            let end_label = sfs
                .end_label()
                .map_err(|e| TaskConversionError::DecodingError(format!("end_label: {e}")))?;

            // A loop over a map steps by position, and records the key it had reached. Find the
            // place from the key: the map's keys may not come back in the order they were in.
            let current_index = match (sequence.as_map(), &current_key) {
                (Some(map), Some(key)) => map.position_after(key),
                _ => current_index as usize,
            };

            Ok(KernelScopeType::ForSequence {
                sequence,
                current_index,
                current_key,
                value_bind,
                key_bind,
                end_label: Label(end_label),
            })
        }
        ScopeTypeUnionRef::ScopeForRange(sfr) => {
            let current_value_ref = sfr
                .current_value()
                .map_err(|e| TaskConversionError::DecodingError(format!("current_value: {e}")))?;
            let current_value = var_from_db_flatbuffer_ref(current_value_ref)?;

            let end_value_ref = sfr
                .end_value()
                .map_err(|e| TaskConversionError::DecodingError(format!("end_value: {e}")))?;
            let end_value = var_from_db_flatbuffer_ref(end_value_ref)?;

            let loop_variable_ref = sfr
                .loop_variable()
                .map_err(|e| TaskConversionError::DecodingError(format!("loop_variable: {e}")))?;
            let loop_variable = name_from_ref(loop_variable_ref)?;

            let end_label = sfr
                .end_label()
                .map_err(|e| TaskConversionError::DecodingError(format!("end_label: {e}")))?;

            decode_for_range_scope(current_value, end_value, loop_variable, Label(end_label))
        }
        ScopeTypeUnionRef::ScopeBlock(_) => Ok(KernelScopeType::Block),
        ScopeTypeUnionRef::ScopeComprehension(_) => Ok(KernelScopeType::Comprehension),
    }
}

// ============================================================================
// Scope Conversion
// ============================================================================

struct DecodedScope {
    scope_type: KernelScopeType,
    valstack_pos: u16,
    start_pos: u16,
    end_pos: u16,
    environment: bool,
}

pub(crate) fn frame_scope_to_flatbuffer(
    frame: &KernelMooStackFrame,
    scope: &KernelScope,
) -> Result<fb::Scope, TaskConversionError> {
    Ok(fb::Scope {
        scope_type: Box::new(scope_type_to_flatbuffer(&frame.scope_type(scope))?),
        valstack_pos: scope.valstack_pos as u64,
        start_pos: scope.start_pos as u64,
        end_pos: scope.end_pos as u64,
        has_environment: scope.environment,
    })
}

fn scope_from_ref(fb: fb::ScopeRef<'_>) -> Result<DecodedScope, TaskConversionError> {
    let scope_type_ref = fb
        .scope_type()
        .map_err(|e| TaskConversionError::DecodingError(format!("scope_type: {e}")))?;
    let valstack_pos = fb
        .valstack_pos()
        .map_err(|e| TaskConversionError::DecodingError(format!("valstack_pos: {e}")))?;
    let start_pos = fb
        .start_pos()
        .map_err(|e| TaskConversionError::DecodingError(format!("start_pos: {e}")))?;
    let end_pos = fb
        .end_pos()
        .map_err(|e| TaskConversionError::DecodingError(format!("end_pos: {e}")))?;
    let has_environment = fb
        .has_environment()
        .map_err(|e| TaskConversionError::DecodingError(format!("has_environment: {e}")))?;

    Ok(DecodedScope {
        scope_type: scope_type_from_ref(scope_type_ref)?,
        valstack_pos: u16::try_from(valstack_pos).map_err(|_| {
            TaskConversionError::DecodingError(format!("valstack_pos out of range: {valstack_pos}"))
        })?,
        start_pos: u16::try_from(start_pos).map_err(|_| {
            TaskConversionError::DecodingError(format!("start_pos out of range: {start_pos}"))
        })?,
        end_pos: u16::try_from(end_pos).map_err(|_| {
            TaskConversionError::DecodingError(format!("end_pos out of range: {end_pos}"))
        })?,
        environment: has_environment,
    })
}

// ============================================================================
// MooStackFrame Conversion
// ============================================================================

pub(crate) fn moo_stack_frame_to_flatbuffer(
    frame: &KernelMooStackFrame,
) -> Result<fb::MooStackFrame, TaskConversionError> {
    let program = frame.program_ref();
    let fb_program = encode_program_to_fb(program)
        .map_err(|e| TaskConversionError::ProgramError(format!("Error encoding program: {e}")))?;

    let fb_pc_type = pc_type_to_flatbuffer(&frame.pc_type)?;

    // Convert environment: Vec<Vec<Option<Var>>>
    let fb_environment: Result<Vec<_>, _> = frame
        .environment
        .to_vec()
        .iter()
        .map(|scope| {
            let vars: Result<Vec<_>, _> = scope
                .iter()
                .map(|opt_var| {
                    match opt_var {
                        Some(v) => var_to_db_flatbuffer(v),
                        // Use empty/None marker - we'll need to represent this as an empty Var
                        None => Ok(var_to_db_flatbuffer(&moor_var::v_none())?),
                    }
                })
                .collect();
            Ok(fb::EnvironmentScope { vars: vars? })
        })
        .collect();
    let fb_environment =
        fb_environment.map_err(|e: moor_schema::convert::VarConversionError| {
            TaskConversionError::VarError(format!("Error encoding environment: {e}"))
        })?;

    let fb_valstack: Result<Vec<_>, _> = frame.valstack.iter().map(var_to_db_flatbuffer).collect();
    let fb_valstack = fb_valstack
        .map_err(|e| TaskConversionError::VarError(format!("Error encoding valstack: {e}")))?;

    let fb_scope_stack: Result<Vec<_>, _> = frame
        .scope_stack
        .iter()
        .map(|scope| frame_scope_to_flatbuffer(frame, scope))
        .collect();
    let fb_scope_stack = fb_scope_stack?;

    let fb_temp = var_to_db_flatbuffer(&frame.temp)
        .map_err(|e| TaskConversionError::VarError(format!("Error encoding temp: {e}")))?;

    let fb_catch_stack: Result<Vec<_>, _> = frame
        .catch_stack()
        .iter()
        .map(|(ct, l)| catch_handler_to_flatbuffer(ct, l))
        .collect();
    let fb_catch_stack = fb_catch_stack?;

    let fb_finally_stack: Result<Vec<_>, _> = frame
        .finally_stack()
        .iter()
        .map(finally_reason_to_flatbuffer)
        .collect();
    let fb_finally_stack = fb_finally_stack?;

    let fb_capture_stack: Result<Vec<_>, TaskConversionError> = frame
        .capture_stack()
        .iter()
        .map(|(name, var)| {
            Ok(fb::CapturedVar {
                name: Box::new(name_to_stored(name)?),
                value: Box::new(var_to_db_flatbuffer(var).map_err(|e| {
                    TaskConversionError::VarError(format!("Error encoding captured var: {e}"))
                })?),
            })
        })
        .collect();
    let fb_capture_stack = fb_capture_stack?;

    Ok(fb::MooStackFrame {
        program: Box::new(fb_program),
        pc: frame.pc as u64,
        pc_type: Box::new(fb_pc_type),
        environment: fb_environment,
        valstack: fb_valstack,
        scope_stack: fb_scope_stack,
        temp: Box::new(fb_temp),
        catch_stack: fb_catch_stack,
        finally_stack: fb_finally_stack,
        capture_stack: fb_capture_stack,
    })
}

pub(crate) fn moo_stack_frame_from_ref(
    fb: fb::MooStackFrameRef<'_>,
) -> Result<KernelMooStackFrame, TaskConversionError> {
    let program_ref = fb
        .program()
        .map_err(|e| TaskConversionError::DecodingError(format!("program: {e}")))?;
    let program = decode_stored_program_ref(program_ref)
        .map_err(|e| TaskConversionError::ProgramError(format!("Error decoding program: {e}")))?;

    let pc_type_ref = fb
        .pc_type()
        .map_err(|e| TaskConversionError::DecodingError(format!("pc_type: {e}")))?;
    let pc_type = pc_type_from_ref(pc_type_ref)?;

    let pc = fb
        .pc()
        .map_err(|e| TaskConversionError::DecodingError(format!("pc: {e}")))?;

    // Convert environment - v_none() is used as sentinel for uninitialized slots
    let environment_vec = fb
        .environment()
        .map_err(|e| TaskConversionError::DecodingError(format!("environment: {e}")))?;
    let environment: Result<Vec<Vec<moor_var::Var>>, TaskConversionError> = environment_vec
        .iter()
        .map(|scope_result| {
            let scope = scope_result
                .map_err(|e| TaskConversionError::DecodingError(format!("env scope: {e}")))?;
            let vars_vec = scope
                .vars()
                .map_err(|e| TaskConversionError::DecodingError(format!("vars: {e}")))?;
            let vars: Result<Vec<_>, TaskConversionError> = vars_vec
                .iter()
                .map(|v_result| {
                    let v = v_result
                        .map_err(|e| TaskConversionError::DecodingError(format!("var: {e}")))?;
                    let var = var_from_db_flatbuffer_ref(v)
                        .map_err(|e| TaskConversionError::VarError(format!("{e}")))?;
                    Ok(var)
                })
                .collect();
            vars
        })
        .collect();
    let environment = environment?;

    let valstack_vec = fb
        .valstack()
        .map_err(|e| TaskConversionError::DecodingError(format!("valstack: {e}")))?;
    let valstack: Result<Vec<_>, TaskConversionError> = valstack_vec
        .iter()
        .map(|v_result| {
            let v =
                v_result.map_err(|e| TaskConversionError::DecodingError(format!("val: {e}")))?;
            var_from_db_flatbuffer_ref(v).map_err(|e| TaskConversionError::VarError(format!("{e}")))
        })
        .collect();
    let valstack = valstack?;

    let scope_stack_vec = fb
        .scope_stack()
        .map_err(|e| TaskConversionError::DecodingError(format!("scope_stack: {e}")))?;
    let scope_stack: Result<Vec<_>, TaskConversionError> = scope_stack_vec
        .iter()
        .map(|s_result| {
            let s =
                s_result.map_err(|e| TaskConversionError::DecodingError(format!("scope: {e}")))?;
            scope_from_ref(s)
        })
        .collect();
    let scope_stack = scope_stack?;

    let temp_ref = fb
        .temp()
        .map_err(|e| TaskConversionError::DecodingError(format!("temp: {e}")))?;
    let temp = var_from_db_flatbuffer_ref(temp_ref)
        .map_err(|e| TaskConversionError::VarError(format!("{e}")))?;

    let catch_stack_vec = fb
        .catch_stack()
        .map_err(|e| TaskConversionError::DecodingError(format!("catch_stack: {e}")))?;
    let catch_stack: Result<Vec<_>, TaskConversionError> = catch_stack_vec
        .iter()
        .map(|c_result| {
            let c =
                c_result.map_err(|e| TaskConversionError::DecodingError(format!("catch: {e}")))?;
            catch_handler_from_ref(c)
        })
        .collect();
    let catch_stack = catch_stack?;

    let finally_stack_vec = fb
        .finally_stack()
        .map_err(|e| TaskConversionError::DecodingError(format!("finally_stack: {e}")))?;
    let finally_stack: Result<Vec<_>, TaskConversionError> = finally_stack_vec
        .iter()
        .map(|f_result| {
            let f = f_result
                .map_err(|e| TaskConversionError::DecodingError(format!("finally: {e}")))?;
            finally_reason_from_ref(f)
        })
        .collect();
    let finally_stack = finally_stack?;

    let capture_stack_vec = fb
        .capture_stack()
        .map_err(|e| TaskConversionError::DecodingError(format!("capture_stack: {e}")))?;
    let capture_stack: Result<Vec<_>, TaskConversionError> = capture_stack_vec
        .iter()
        .map(|c_result| {
            let c = c_result
                .map_err(|e| TaskConversionError::DecodingError(format!("capture: {e}")))?;
            let name_ref = c
                .name()
                .map_err(|e| TaskConversionError::DecodingError(format!("capture name: {e}")))?;
            let value_ref = c
                .value()
                .map_err(|e| TaskConversionError::DecodingError(format!("capture value: {e}")))?;
            Ok((
                name_from_ref(name_ref)?,
                var_from_db_flatbuffer_ref(value_ref)?,
            ))
        })
        .collect();
    let capture_stack = capture_stack?;

    let mut frame = KernelMooStackFrame::with_environment(program, environment);
    frame.pc = u16::try_from(pc)
        .map_err(|_| TaskConversionError::DecodingError(format!("pc out of range: {pc}")))?;
    frame.pc_type = pc_type;
    frame.valstack = valstack;
    for scope in scope_stack {
        frame.restore_scope(
            scope.scope_type,
            scope.valstack_pos,
            scope.start_pos,
            scope.end_pos,
            scope.environment,
        );
    }
    frame.temp = temp;
    frame.set_scratch_stacks(catch_stack, finally_stack, capture_stack);

    Ok(frame)
}

// ============================================================================
// BfFrame Conversion
// ============================================================================

pub(crate) fn bf_frame_to_flatbuffer(
    frame: &KernelBuiltinFrame,
) -> Result<fb::BfFrame, TaskConversionError> {
    let fb_trampoline_arg = frame
        .bf_trampoline_arg
        .as_ref()
        .map(var_to_db_flatbuffer)
        .transpose()
        .map_err(|e| {
            TaskConversionError::VarError(format!("Error encoding bf_trampoline_arg: {e}"))
        })?;

    let fb_return_value = frame
        .return_value
        .as_ref()
        .map(var_to_db_flatbuffer)
        .transpose()
        .map_err(|e| TaskConversionError::VarError(format!("Error encoding return_value: {e}")))?;

    Ok(fb::BfFrame {
        bf_id: frame.bf_id.0,
        bf_trampoline: frame.bf_trampoline.unwrap_or(0) as u64,
        has_trampoline: frame.bf_trampoline.is_some(),
        bf_trampoline_arg: fb_trampoline_arg.map(Box::new),
        return_value: fb_return_value.map(Box::new),
    })
}

pub(crate) fn bf_frame_from_ref(
    fb: fb::BfFrameRef<'_>,
) -> Result<KernelBuiltinFrame, TaskConversionError> {
    let has_trampoline = fb
        .has_trampoline()
        .map_err(|e| TaskConversionError::DecodingError(format!("has_trampoline: {e}")))?;
    let bf_trampoline = if has_trampoline {
        let val = fb
            .bf_trampoline()
            .map_err(|e| TaskConversionError::DecodingError(format!("bf_trampoline: {e}")))?;
        Some(val as usize)
    } else {
        None
    };

    let bf_trampoline_arg = fb
        .bf_trampoline_arg()
        .map_err(|e| TaskConversionError::DecodingError(format!("bf_trampoline_arg: {e}")))?
        .map(|v| var_from_db_flatbuffer_ref(v))
        .transpose()
        .map_err(|e| TaskConversionError::VarError(format!("bf_trampoline_arg: {e}")))?;

    let return_value = fb
        .return_value()
        .map_err(|e| TaskConversionError::DecodingError(format!("return_value: {e}")))?
        .map(|v| var_from_db_flatbuffer_ref(v))
        .transpose()
        .map_err(|e| TaskConversionError::VarError(format!("return_value: {e}")))?;

    let bf_id = fb
        .bf_id()
        .map_err(|e| TaskConversionError::DecodingError(format!("bf_id: {e}")))?;

    Ok(KernelBuiltinFrame::from_parts(
        moor_compiler::BuiltinId(bf_id),
        moor_var::List::mk_list(&[]),
        bf_trampoline,
        bf_trampoline_arg,
        return_value,
    ))
}

pub(crate) fn native_frame_to_flatbuffer(
    frame: &KernelNativeFrame,
) -> Result<fb::NativeFrame, TaskConversionError> {
    let encode = |value: &Var, what: &str| {
        var_to_db_flatbuffer(value)
            .map_err(|e| TaskConversionError::VarError(format!("Error encoding {what}: {e}")))
    };
    Ok(fb::NativeFrame {
        library: Box::new(convert_schema::symbol_to_flatbuffer_struct(
            &frame.program.library,
        )),
        function: Box::new(convert_schema::symbol_to_flatbuffer_struct(
            &frame.program.function,
        )),
        caller: Box::new(encode(&frame.caller, "caller")?),
        step: frame.step,
        state: frame
            .state
            .as_ref()
            .map(|v| encode(v, "state"))
            .transpose()?
            .map(Box::new),
        return_value: frame
            .return_value
            .as_ref()
            .map(|v| encode(v, "return_value"))
            .transpose()?
            .map(Box::new),
        parsing: Some(
            frame
                .parsing
                .iter()
                .map(|v| encode(v, "parsing"))
                .collect::<Result<Vec<_>, _>>()?,
        ),
    })
}

pub(crate) fn native_frame_from_ref(
    fb: fb::NativeFrameRef<'_>,
) -> Result<KernelNativeFrame, TaskConversionError> {
    let decoding =
        |what: &str, e: String| TaskConversionError::DecodingError(format!("{what}: {e}"));
    let library = fb
        .library()
        .map_err(|e| decoding("library", e.to_string()))
        .and_then(|s| {
            convert_schema::symbol_from_ref(s).map_err(|e| decoding("library", e.to_string()))
        })?;
    let function = fb
        .function()
        .map_err(|e| decoding("function", e.to_string()))
        .and_then(|s| {
            convert_schema::symbol_from_ref(s).map_err(|e| decoding("function", e.to_string()))
        })?;
    let caller =
        var_from_db_flatbuffer_ref(fb.caller().map_err(|e| decoding("caller", e.to_string()))?)
            .map_err(|e| TaskConversionError::VarError(format!("caller: {e}")))?;
    let state = fb
        .state()
        .map_err(|e| decoding("state", e.to_string()))?
        .map(|v| var_from_db_flatbuffer_ref(v))
        .transpose()
        .map_err(|e| TaskConversionError::VarError(format!("state: {e}")))?;
    let return_value = fb
        .return_value()
        .map_err(|e| decoding("return_value", e.to_string()))?
        .map(|v| var_from_db_flatbuffer_ref(v))
        .transpose()
        .map_err(|e| TaskConversionError::VarError(format!("return_value: {e}")))?;
    let parsing = match fb
        .parsing()
        .map_err(|e| decoding("parsing", e.to_string()))?
    {
        Some(parsing) => parsing
            .iter()
            .map(|v| {
                v.map_err(|e| decoding("parsing", e.to_string()))
                    .and_then(|v| {
                        var_from_db_flatbuffer_ref(v)
                            .map_err(|e| TaskConversionError::VarError(format!("parsing: {e}")))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?,
        None => vec![moor_var::v_none(); moor_vm::PARSING_GLOBALS.len()],
    };
    Ok(KernelNativeFrame {
        program: moor_var::program::NativeProgram { library, function },
        caller,
        // The activation's arguments, restored with it.
        args: moor_var::List::mk_list(&[]),
        step: fb.step().map_err(|e| decoding("step", e.to_string()))?,
        state,
        return_value,
        parsing,
    })
}

// ============================================================================
// Frame Conversion
// ============================================================================

pub(crate) fn frame_to_flatbuffer(frame: &KernelFrame) -> Result<fb::Frame, TaskConversionError> {
    use fb::FrameUnion;

    let frame_union = match frame {
        KernelFrame::Moo(moo_frame) => {
            let fb_moo = moo_stack_frame_to_flatbuffer(moo_frame)?;
            FrameUnion::MooFrame(Box::new(fb::MooFrame {
                frame: Box::new(fb_moo),
            }))
        }
        KernelFrame::Bf(bf_frame) => {
            let fb_bf = bf_frame_to_flatbuffer(bf_frame)?;
            FrameUnion::BfFrame(Box::new(fb_bf))
        }
        KernelFrame::Native(native_frame) => {
            FrameUnion::NativeFrame(Box::new(native_frame_to_flatbuffer(native_frame)?))
        }
    };

    Ok(fb::Frame { frame: frame_union })
}

pub(crate) fn frame_from_ref(fb: fb::FrameRef<'_>) -> Result<KernelFrame, TaskConversionError> {
    use fb::FrameUnionRef;

    let frame_union = fb
        .frame()
        .map_err(|e| TaskConversionError::DecodingError(format!("frame union: {e}")))?;

    match frame_union {
        FrameUnionRef::MooFrame(mf) => {
            let moo_frame_ref = mf
                .frame()
                .map_err(|e| TaskConversionError::DecodingError(format!("moo frame: {e}")))?;
            let moo_frame = moo_stack_frame_from_ref(moo_frame_ref)?;
            Ok(KernelFrame::Moo(moo_frame))
        }
        FrameUnionRef::BfFrame(bf) => {
            let bf_frame = bf_frame_from_ref(bf)?;
            Ok(KernelFrame::Bf(bf_frame))
        }
        FrameUnionRef::NativeFrame(native) => {
            Ok(KernelFrame::Native(native_frame_from_ref(native)?))
        }
    }
}

// ============================================================================
// Activation Conversion
// ============================================================================

fn capability_grant_to_flatbuffer(grant: CapabilityGrant) -> fb::CapabilityGrant {
    use fb::CapabilityGrantKind as Kind;
    let (kind, obj, property, verb, builtin) = match grant {
        CapabilityGrant::ObjectRead(obj) => (Kind::ObjectRead, Some(obj), None, None, None),
        CapabilityGrant::ObjectWrite(obj) => (Kind::ObjectWrite, Some(obj), None, None, None),
        CapabilityGrant::ObjectRename(obj) => (Kind::ObjectRename, Some(obj), None, None, None),
        CapabilityGrant::ObjectMove(obj) => (Kind::ObjectMove, Some(obj), None, None, None),
        CapabilityGrant::ObjectRecycle(obj) => (Kind::ObjectRecycle, Some(obj), None, None, None),
        CapabilityGrant::ObjectChparent(obj) => (Kind::ObjectChparent, Some(obj), None, None, None),
        CapabilityGrant::PropertyRead { obj, prop } => {
            (Kind::PropertyRead, Some(obj), Some(prop), None, None)
        }
        CapabilityGrant::PropertyWrite { obj, prop } => {
            (Kind::PropertyWrite, Some(obj), Some(prop), None, None)
        }
        CapabilityGrant::PropertyDefine(obj) => (Kind::PropertyDefine, Some(obj), None, None, None),
        CapabilityGrant::PropertyDelete { obj, prop } => {
            (Kind::PropertyDelete, Some(obj), Some(prop), None, None)
        }
        CapabilityGrant::VerbRead { obj, verb } => {
            (Kind::VerbRead, Some(obj), None, Some(verb), None)
        }
        CapabilityGrant::VerbWrite { obj, verb } => {
            (Kind::VerbWrite, Some(obj), None, Some(verb), None)
        }
        CapabilityGrant::VerbProgram { obj, verb } => {
            (Kind::VerbProgram, Some(obj), None, Some(verb), None)
        }
        CapabilityGrant::VerbAdd(obj) => (Kind::VerbAdd, Some(obj), None, None, None),
        CapabilityGrant::VerbCall { obj, verb } => {
            (Kind::VerbCall, Some(obj), None, Some(verb), None)
        }
        CapabilityGrant::ObjectList => (Kind::ObjectList, None, None, None, None),
        CapabilityGrant::BuiltinCall(sym) => (Kind::BuiltinCall, None, None, None, Some(sym)),
    };

    fb::CapabilityGrant {
        kind,
        obj: obj.map(|o| Box::new(convert_schema::obj_to_flatbuffer_struct(&o))),
        property: property.map(|p| Box::new(convert_schema::symbol_to_flatbuffer_struct(&p))),
        verb: verb.map(|v| Box::new(convert_schema::uuid_to_flatbuffer_struct(&v))),
        builtin: builtin.map(|b| Box::new(convert_schema::symbol_to_flatbuffer_struct(&b))),
    }
}

fn grant_obj(grant_ref: &fb::CapabilityGrantRef<'_>) -> Result<moor_var::Obj, TaskConversionError> {
    let obj_ref = grant_ref
        .obj()
        .map_err(|e| TaskConversionError::DecodingError(format!("grant obj: {e}")))?
        .ok_or_else(|| TaskConversionError::DecodingError("grant missing obj".to_string()))?;
    convert_schema::obj_from_ref(obj_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("grant obj: {e}")))
}

fn grant_property(
    grant_ref: &fb::CapabilityGrantRef<'_>,
) -> Result<moor_var::Symbol, TaskConversionError> {
    let prop_ref = grant_ref
        .property()
        .map_err(|e| TaskConversionError::DecodingError(format!("grant property: {e}")))?
        .ok_or_else(|| TaskConversionError::DecodingError("grant missing property".to_string()))?;
    convert_schema::symbol_from_ref(prop_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("grant property: {e}")))
}

fn grant_verb(grant_ref: &fb::CapabilityGrantRef<'_>) -> Result<uuid::Uuid, TaskConversionError> {
    let verb_ref = grant_ref
        .verb()
        .map_err(|e| TaskConversionError::DecodingError(format!("grant verb: {e}")))?
        .ok_or_else(|| TaskConversionError::DecodingError("grant missing verb".to_string()))?;
    convert_schema::uuid_from_ref(verb_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("grant verb: {e}")))
}

fn grant_builtin(
    grant_ref: &fb::CapabilityGrantRef<'_>,
) -> Result<moor_var::Symbol, TaskConversionError> {
    let builtin_ref = grant_ref
        .builtin()
        .map_err(|e| TaskConversionError::DecodingError(format!("grant builtin: {e}")))?
        .ok_or_else(|| TaskConversionError::DecodingError("grant missing builtin".to_string()))?;
    convert_schema::symbol_from_ref(builtin_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("grant builtin: {e}")))
}

fn capability_grant_from_ref(
    grant: fb::CapabilityGrantRef<'_>,
) -> Result<CapabilityGrant, TaskConversionError> {
    use fb::CapabilityGrantKind as Kind;
    match grant
        .kind()
        .map_err(|e| TaskConversionError::DecodingError(format!("grant kind: {e}")))?
    {
        Kind::ObjectRead => Ok(CapabilityGrant::ObjectRead(grant_obj(&grant)?)),
        Kind::ObjectWrite => Ok(CapabilityGrant::ObjectWrite(grant_obj(&grant)?)),
        Kind::ObjectRename => Ok(CapabilityGrant::ObjectRename(grant_obj(&grant)?)),
        Kind::ObjectMove => Ok(CapabilityGrant::ObjectMove(grant_obj(&grant)?)),
        Kind::ObjectRecycle => Ok(CapabilityGrant::ObjectRecycle(grant_obj(&grant)?)),
        Kind::ObjectChparent => Ok(CapabilityGrant::ObjectChparent(grant_obj(&grant)?)),
        Kind::PropertyRead => Ok(CapabilityGrant::PropertyRead {
            obj: grant_obj(&grant)?,
            prop: grant_property(&grant)?,
        }),
        Kind::PropertyWrite => Ok(CapabilityGrant::PropertyWrite {
            obj: grant_obj(&grant)?,
            prop: grant_property(&grant)?,
        }),
        Kind::PropertyDefine => Ok(CapabilityGrant::PropertyDefine(grant_obj(&grant)?)),
        Kind::PropertyDelete => Ok(CapabilityGrant::PropertyDelete {
            obj: grant_obj(&grant)?,
            prop: grant_property(&grant)?,
        }),
        Kind::VerbRead => Ok(CapabilityGrant::VerbRead {
            obj: grant_obj(&grant)?,
            verb: grant_verb(&grant)?,
        }),
        Kind::VerbWrite => Ok(CapabilityGrant::VerbWrite {
            obj: grant_obj(&grant)?,
            verb: grant_verb(&grant)?,
        }),
        Kind::VerbProgram => Ok(CapabilityGrant::VerbProgram {
            obj: grant_obj(&grant)?,
            verb: grant_verb(&grant)?,
        }),
        Kind::VerbAdd => Ok(CapabilityGrant::VerbAdd(grant_obj(&grant)?)),
        Kind::VerbCall => Ok(CapabilityGrant::VerbCall {
            obj: grant_obj(&grant)?,
            verb: grant_verb(&grant)?,
        }),
        Kind::ObjectList => Ok(CapabilityGrant::ObjectList),
        Kind::BuiltinCall => Ok(CapabilityGrant::BuiltinCall(grant_builtin(&grant)?)),
    }
}

pub(crate) fn activation_to_flatbuffer(
    activation: &KernelActivation,
) -> Result<fb::Activation, TaskConversionError> {
    let fb_frame = frame_to_flatbuffer(&activation.frame)?;

    let fb_this = var_to_db_flatbuffer(&activation.this)
        .map_err(|e| TaskConversionError::VarError(format!("Error encoding this: {e}")))?;

    let fb_player = convert_schema::obj_to_flatbuffer_struct(&activation.player());

    let fb_args: Result<Vec<_>, _> = activation
        .args()
        .iter()
        .map(|v| var_to_db_flatbuffer(&v))
        .collect();
    let fb_args =
        fb_args.map_err(|e| TaskConversionError::VarError(format!("Error encoding args: {e}")))?;

    let fb_verb_name = convert_schema::symbol_to_flatbuffer_struct(&activation.verb_name);

    let serialized_verbdef = activation.verbdef.with_name(activation.verb_name);
    let fb_verbdef = convert_schema::verbdef_to_flatbuffer(&serialized_verbdef)
        .map_err(|e| TaskConversionError::EncodingError(format!("Error encoding verbdef: {e}")))?;

    let fb_permissions =
        convert_schema::obj_to_flatbuffer_struct(&activation.authority_principal());

    let fb_grants = {
        let authority = activation.authority();
        let grants = authority.grants();
        if grants.is_empty() {
            None
        } else {
            Some(grants.iter().map(capability_grant_to_flatbuffer).collect())
        }
    };

    Ok(fb::Activation {
        frame: Box::new(fb_frame),
        this: Box::new(fb_this),
        player: Box::new(fb_player),
        args: fb_args,
        verb_name: Box::new(fb_verb_name),
        verbdef: Box::new(fb_verbdef),
        permissions: Box::new(fb_permissions),
        permissions_flags: activation.authority_flags().to_u16(),
        grants: fb_grants,
    })
}

pub(crate) fn activation_from_ref(
    fb: fb::ActivationRef<'_>,
) -> Result<KernelActivation, TaskConversionError> {
    let frame_ref = fb
        .frame()
        .map_err(|e| TaskConversionError::DecodingError(format!("frame: {e}")))?;
    let mut frame = frame_from_ref(frame_ref)?;

    let this_ref = fb
        .this()
        .map_err(|e| TaskConversionError::DecodingError(format!("this: {e}")))?;
    let this = var_from_db_flatbuffer_ref(this_ref)
        .map_err(|e| TaskConversionError::VarError(format!("this: {e}")))?;

    let player_ref = fb
        .player()
        .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;
    let player = convert_schema::obj_from_ref(player_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;

    let args_vec = fb
        .args()
        .map_err(|e| TaskConversionError::DecodingError(format!("args: {e}")))?;
    let args: Result<Vec<_>, TaskConversionError> = args_vec
        .iter()
        .map(|v_result| {
            let v =
                v_result.map_err(|e| TaskConversionError::DecodingError(format!("arg: {e}")))?;
            var_from_db_flatbuffer_ref(v)
                .map_err(|e| TaskConversionError::VarError(format!("arg: {e}")))
        })
        .collect();
    let args = moor_var::List::mk_list(&args?);
    match &mut frame {
        KernelFrame::Moo(moo_frame) => {
            if moo_frame.get_gvar(GlobalName::args).is_none() {
                moo_frame.set_gvar(GlobalName::args, args.into());
            }
        }
        KernelFrame::Bf(bf_frame) => {
            bf_frame.args = args;
        }
        KernelFrame::Native(native_frame) => {
            native_frame.args = args;
        }
    }

    let verb_name_ref = fb
        .verb_name()
        .map_err(|e| TaskConversionError::DecodingError(format!("verb_name: {e}")))?;
    let verb_name = convert_schema::symbol_from_ref(verb_name_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("verb_name: {e}")))?;

    let verbdef_ref = fb
        .verbdef()
        .map_err(|e| TaskConversionError::DecodingError(format!("verbdef: {e}")))?;
    let verbdef = verbdef_from_ref(verbdef_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("verbdef: {e}")))?;

    let permissions_ref = fb
        .permissions()
        .map_err(|e| TaskConversionError::DecodingError(format!("permissions: {e}")))?;
    let permissions = convert_schema::obj_from_ref(permissions_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("permissions: {e}")))?;

    let permissions_flags_raw = fb
        .permissions_flags()
        .map_err(|e| TaskConversionError::DecodingError(format!("permissions_flags: {e}")))?;
    let permissions_flags = BitEnum::from_u16(permissions_flags_raw);

    let grants = match fb
        .grants()
        .map_err(|e| TaskConversionError::DecodingError(format!("grants: {e}")))?
    {
        None => CapabilityGrants::empty(),
        Some(grants_ref) => {
            let mut grants = Vec::with_capacity(grants_ref.len());
            for grant in grants_ref.iter() {
                let grant =
                    grant.map_err(|e| TaskConversionError::DecodingError(format!("grant: {e}")))?;
                grants.push(capability_grant_from_ref(grant)?);
            }
            CapabilityGrants::from_vec(grants)
        }
    };

    Ok(KernelActivation::from_parts(
        frame,
        this,
        player,
        verb_name,
        verbdef.as_resolved(),
        TaskPermissions::with_grants(permissions, permissions_flags, grants),
    ))
}

// ============================================================================
// VMExecState Conversion
// ============================================================================

pub(crate) fn vm_exec_state_to_flatbuffer(
    state: &KernelExecState,
) -> Result<fb::VmExecState, TaskConversionError> {
    let fb_activation_stack: Result<Vec<_>, _> =
        state.stack.iter().map(activation_to_flatbuffer).collect();
    let fb_activation_stack = fb_activation_stack?;

    let start_time_nanos = state
        .start_time
        .and_then(|st| st.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    let root_caller_perms = (!state.root_caller_perms.is_nothing()).then(|| {
        Box::new(convert_schema::obj_to_flatbuffer_struct(
            &state.root_caller_perms,
        ))
    });

    let task_local = state
        .task_local
        .as_ref()
        .map(var_to_db_flatbuffer)
        .transpose()?
        .map(Box::new);

    Ok(fb::VmExecState {
        activation_stack: fb_activation_stack,
        tick_count: state.tick_count as u64,
        start_time_nanos,
        root_caller_perms,
        task_local,
    })
}

pub(crate) fn vm_exec_state_from_ref(
    fb: fb::VmExecStateRef<'_>,
) -> Result<KernelExecState, TaskConversionError> {
    let activation_stack_vec = fb
        .activation_stack()
        .map_err(|e| TaskConversionError::DecodingError(format!("activation_stack: {e}")))?;
    let stack: Result<Vec<_>, TaskConversionError> = activation_stack_vec
        .iter()
        .map(|a_result| {
            let a = a_result
                .map_err(|e| TaskConversionError::DecodingError(format!("activation: {e}")))?;
            activation_from_ref(a)
        })
        .collect();
    let stack = stack?;

    let tick_count = fb
        .tick_count()
        .map_err(|e| TaskConversionError::DecodingError(format!("tick_count: {e}")))?;

    let start_time_nanos = fb
        .start_time_nanos()
        .map_err(|e| TaskConversionError::DecodingError(format!("start_time_nanos: {e}")))?;
    let start_time = if start_time_nanos > 0 {
        Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(start_time_nanos))
    } else {
        None
    };

    let root_caller_perms = match fb
        .root_caller_perms()
        .map_err(|e| TaskConversionError::DecodingError(format!("root_caller_perms: {e}")))?
    {
        Some(obj_ref) => convert_schema::obj_from_ref(obj_ref)
            .map_err(|e| TaskConversionError::DecodingError(format!("root_caller_perms: {e}")))?,
        None => NOTHING,
    };

    // Records saved before task-local values existed have no field, and load as unset.
    let task_local = fb
        .task_local()
        .map_err(|e| TaskConversionError::DecodingError(format!("task_local: {e}")))?
        .map(var_from_db_flatbuffer_ref)
        .transpose()?;

    Ok(KernelExecState {
        task_id: 0, // Will be set by caller
        stack,
        tick_slice: 0,
        max_ticks: 0, // Will be set by caller
        tick_count: tick_count as usize,
        start_time,
        start_instant: None,
        maximum_time: None, // Will be set by caller
        root_caller_perms,
        task_local,
        pending_raise_error: None,
        program_cache_stats: Default::default(),
        program_cache_total_slots: 0,
        program_cache_live_slots: 0,
        program_cache_key_count: 0,
        unsync: Default::default(),
    })
}

// ============================================================================
// VmHost Conversion
// ============================================================================

pub(crate) fn vm_host_from_ref(fb: fb::VmHostRef<'_>) -> Result<KernelVmHost, TaskConversionError> {
    let task_id = fb
        .task_id()
        .map_err(|e| TaskConversionError::DecodingError(format!("task_id: {e}")))?;
    let max_stack_depth = fb
        .max_stack_depth()
        .map_err(|e| TaskConversionError::DecodingError(format!("max_stack_depth: {e}")))?;
    let max_ticks = fb
        .max_ticks()
        .map_err(|e| TaskConversionError::DecodingError(format!("max_ticks: {e}")))?;
    let max_time_ms = fb
        .max_time_ms()
        .map_err(|e| TaskConversionError::DecodingError(format!("max_time_ms: {e}")))?;
    let exec_state_ref = fb
        .exec_state()
        .map_err(|e| TaskConversionError::DecodingError(format!("exec_state: {e}")))?;

    let mut exec_state = vm_exec_state_from_ref(exec_state_ref)?;
    exec_state.task_id = task_id as usize;
    exec_state.max_ticks = max_ticks as usize;
    exec_state.maximum_time = Some(Duration::from_millis(max_time_ms));

    Ok(KernelVmHost {
        vm_exec_state: exec_state,
        max_stack_depth: max_stack_depth as usize,
        max_ticks: max_ticks as usize,
        max_time: Duration::from_millis(max_time_ms),
        running: true,
        passed_limit: None,
        unsync: Default::default(),
    })
}

// ============================================================================
// TaskState Conversion
// ============================================================================

fn task_state_to_flatbuffer(state: &KernelTaskState) -> Result<fb::TaskState, TaskConversionError> {
    let state_union = match state {
        KernelTaskState::Pending(start) => {
            let fb_start = task_start_to_flatbuffer(start)?;
            fb::TaskStateUnion::TaskCreated(Box::new(fb::TaskCreated {
                start: fb_start.start,
            }))
        }
        KernelTaskState::Prepared(start) => {
            let fb_start = task_start_to_flatbuffer(start)?;
            fb::TaskStateUnion::TaskRunning(Box::new(fb::TaskRunning {
                start: fb_start.start,
            }))
        }
    };

    Ok(fb::TaskState { state: state_union })
}

// ============================================================================
// TaskStart Conversion
// ============================================================================

pub(crate) fn task_start_to_flatbuffer(
    task_start: &KernelTaskStart,
) -> Result<fb::TaskStart, TaskConversionError> {
    use fb::TaskStartUnion;

    let start_union = match task_start {
        KernelTaskStart::StartCommandVerb {
            handler_object,
            player,
            command,
        } => TaskStartUnion::StartCommandVerb(Box::new(fb::StartCommandVerb {
            handler_object: Box::new(convert_schema::obj_to_flatbuffer_struct(handler_object)),
            player: Box::new(convert_schema::obj_to_flatbuffer_struct(player)),
            command: command.clone(),
        })),
        KernelTaskStart::StartDoCommand {
            handler_object,
            player,
            command,
        } => TaskStartUnion::StartDoCommand(Box::new(fb::StartDoCommand {
            handler_object: Box::new(convert_schema::obj_to_flatbuffer_struct(handler_object)),
            player: Box::new(convert_schema::obj_to_flatbuffer_struct(player)),
            command: command.clone(),
        })),
        KernelTaskStart::StartVerb {
            player,
            vloc,
            verb,
            args,
            argstr,
        } => {
            let fb_vloc = var_to_db_flatbuffer(vloc)
                .map_err(|e| TaskConversionError::VarError(format!("Error encoding vloc: {e}")))?;
            let fb_args: Result<Vec<_>, _> =
                args.iter().map(|v| var_to_db_flatbuffer(&v)).collect();
            let fb_args = fb_args
                .map_err(|e| TaskConversionError::VarError(format!("Error encoding args: {e}")))?;

            TaskStartUnion::StartVerb(Box::new(fb::StartVerb {
                player: Box::new(convert_schema::obj_to_flatbuffer_struct(player)),
                vloc: Box::new(fb_vloc),
                verb: Box::new(convert_schema::symbol_to_flatbuffer_struct(verb)),
                args: fb_args,
                argstr: argstr
                    .as_string()
                    .map(|x| x.to_string())
                    .unwrap_or("".to_string()),
            }))
        }
        KernelTaskStart::StartFork {
            fork_request,
            suspended,
        } => {
            let fb_fork = fork_to_flatbuffer(fork_request)?;
            let suspended_nanos = if *suspended {
                // Use a sentinel value to indicate suspended
                u64::MAX
            } else {
                0
            };

            TaskStartUnion::StartFork(Box::new(fb::StartFork {
                fork_request: Box::new(fb_fork),
                suspended_nanos,
            }))
        }
        KernelTaskStart::StartEval {
            player, program, ..
        } => {
            // initial_env is not serialized - it's ephemeral and only used during task creation.
            // By the time a task could suspend, the environment has already been applied to the frame.
            let fb_program = encode_program_to_fb(program).map_err(|e| {
                TaskConversionError::ProgramError(format!("Error encoding program: {e}"))
            })?;

            TaskStartUnion::StartEval(Box::new(fb::StartEval {
                player: Box::new(convert_schema::obj_to_flatbuffer_struct(player)),
                program: Box::new(fb_program),
            }))
        }
        KernelTaskStart::StartScheduled {
            schedule_id,
            player,
            vloc,
            verb,
            args,
        } => {
            let fb_args: Result<Vec<_>, _> =
                args.iter().map(|v| var_to_db_flatbuffer(&v)).collect();
            let fb_args = fb_args
                .map_err(|e| TaskConversionError::VarError(format!("Error encoding args: {e}")))?;

            TaskStartUnion::StartScheduled(Box::new(fb::StartScheduled {
                schedule_id: *schedule_id,
                player: Box::new(convert_schema::obj_to_flatbuffer_struct(player)),
                vloc: Box::new(convert_schema::objectref_to_flatbuffer_struct(vloc)),
                verb: Box::new(convert_schema::symbol_to_flatbuffer_struct(verb)),
                args: fb_args,
            }))
        }
        KernelTaskStart::StartExceptionHandler { .. } => {
            // Exception handlers don't get suspended, so they shouldn't be serialized
            panic!("Attempted to serialize StartExceptionHandler task state");
        }
        KernelTaskStart::StartBatchWorldState { .. } => {
            // Batch world state tasks execute synchronously in setup_task_start and never suspend
            panic!("Attempted to serialize StartBatchWorldState task state");
        }
    };

    Ok(fb::TaskStart { start: start_union })
}

pub(crate) fn task_start_from_ref_union(
    fb: fb::TaskStartUnionRef<'_>,
) -> Result<KernelTaskStart, TaskConversionError> {
    use fb::TaskStartUnionRef;

    match fb {
        TaskStartUnionRef::StartCommandVerb(scv) => {
            let handler_object_ref = scv
                .handler_object()
                .map_err(|e| TaskConversionError::DecodingError(format!("handler_object: {e}")))?;
            let handler_object = convert_schema::obj_from_ref(handler_object_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("handler_object: {e}")))?;

            let player_ref = scv
                .player()
                .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;
            let player = convert_schema::obj_from_ref(player_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;

            let command = scv
                .command()
                .map_err(|e| TaskConversionError::DecodingError(format!("command: {e}")))?;

            Ok(KernelTaskStart::StartCommandVerb {
                handler_object,
                player,
                command: command.to_string(),
            })
        }
        TaskStartUnionRef::StartDoCommand(sdc) => {
            let handler_object_ref = sdc
                .handler_object()
                .map_err(|e| TaskConversionError::DecodingError(format!("handler_object: {e}")))?;
            let handler_object = convert_schema::obj_from_ref(handler_object_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("handler_object: {e}")))?;

            let player_ref = sdc
                .player()
                .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;
            let player = convert_schema::obj_from_ref(player_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;

            let command = sdc
                .command()
                .map_err(|e| TaskConversionError::DecodingError(format!("command: {e}")))?;

            Ok(KernelTaskStart::StartDoCommand {
                handler_object,
                player,
                command: command.to_string(),
            })
        }
        TaskStartUnionRef::StartVerb(sv) => {
            let player_ref = sv
                .player()
                .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;
            let player = convert_schema::obj_from_ref(player_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;

            let vloc_ref = sv
                .vloc()
                .map_err(|e| TaskConversionError::DecodingError(format!("vloc: {e}")))?;
            let vloc = var_from_db_flatbuffer_ref(vloc_ref)
                .map_err(|e| TaskConversionError::VarError(format!("vloc: {e}")))?;

            let verb_ref = sv
                .verb()
                .map_err(|e| TaskConversionError::DecodingError(format!("verb: {e}")))?;
            let verb = convert_schema::symbol_from_ref(verb_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("verb: {e}")))?;

            let args_vec = sv
                .args()
                .map_err(|e| TaskConversionError::DecodingError(format!("args: {e}")))?;
            let args: Result<Vec<_>, TaskConversionError> = args_vec
                .iter()
                .map(|v_result| {
                    let v = v_result
                        .map_err(|e| TaskConversionError::DecodingError(format!("arg: {e}")))?;
                    var_from_db_flatbuffer_ref(v)
                        .map_err(|e| TaskConversionError::VarError(format!("arg: {e}")))
                })
                .collect();
            let args = moor_var::List::mk_list(&args?);

            let argstr = sv
                .argstr()
                .map_err(|e| TaskConversionError::DecodingError(format!("argstr: {e}")))?;

            Ok(KernelTaskStart::StartVerb {
                player,
                vloc,
                verb,
                args,
                argstr: v_str(argstr),
            })
        }
        TaskStartUnionRef::StartFork(sf) => {
            let fork_request_ref = sf
                .fork_request()
                .map_err(|e| TaskConversionError::DecodingError(format!("fork_request: {e}")))?;
            let fork_request = fork_from_ref(fork_request_ref)?;

            let suspended_nanos = sf
                .suspended_nanos()
                .map_err(|e| TaskConversionError::DecodingError(format!("suspended_nanos: {e}")))?;
            let suspended = suspended_nanos == u64::MAX;

            Ok(KernelTaskStart::StartFork {
                fork_request: Box::new(fork_request),
                suspended,
            })
        }
        TaskStartUnionRef::StartEval(se) => {
            let player_ref = se
                .player()
                .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;
            let player = convert_schema::obj_from_ref(player_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;

            let program_ref = se
                .program()
                .map_err(|e| TaskConversionError::DecodingError(format!("program: {e}")))?;
            let program = decode_stored_program_ref(program_ref)
                .map_err(|e| TaskConversionError::ProgramError(format!("program: {e}")))?;

            // initial_env is None because it's not serialized - it's ephemeral
            Ok(KernelTaskStart::StartEval {
                player,
                program,
                initial_env: None,
            })
        }
        TaskStartUnionRef::StartScheduled(ss) => {
            let schedule_id = ss
                .schedule_id()
                .map_err(|e| TaskConversionError::DecodingError(format!("schedule_id: {e}")))?;

            let player_ref = ss
                .player()
                .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;
            let player = convert_schema::obj_from_ref(player_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;

            let vloc_ref = ss
                .vloc()
                .map_err(|e| TaskConversionError::DecodingError(format!("vloc: {e}")))?;
            let vloc = convert_schema::objectref_from_ref(vloc_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("vloc: {e}")))?;

            let verb_ref = ss
                .verb()
                .map_err(|e| TaskConversionError::DecodingError(format!("verb: {e}")))?;
            let verb = convert_schema::symbol_from_ref(verb_ref)
                .map_err(|e| TaskConversionError::DecodingError(format!("verb: {e}")))?;

            let args_vec = ss
                .args()
                .map_err(|e| TaskConversionError::DecodingError(format!("args: {e}")))?;
            let args: Result<Vec<_>, TaskConversionError> = args_vec
                .iter()
                .map(|v_result| {
                    let v = v_result
                        .map_err(|e| TaskConversionError::DecodingError(format!("arg: {e}")))?;
                    var_from_db_flatbuffer_ref(v)
                        .map_err(|e| TaskConversionError::VarError(format!("arg: {e}")))
                })
                .collect();
            let args = moor_var::List::mk_list(&args?);

            Ok(KernelTaskStart::StartScheduled {
                schedule_id,
                player,
                vloc,
                verb,
                args,
            })
        }
    }
}

fn task_state_from_ref(fb: fb::TaskStateRef<'_>) -> Result<KernelTaskState, TaskConversionError> {
    use fb::TaskStateUnionRef;

    let state_union = fb
        .state()
        .map_err(|e| TaskConversionError::DecodingError(format!("state: {e}")))?;

    match state_union {
        TaskStateUnionRef::TaskCreated(created) => {
            let start_union = created
                .start()
                .map_err(|e| TaskConversionError::DecodingError(format!("start: {e}")))?;
            let task_start = task_start_from_ref_union(start_union)?;
            Ok(KernelTaskState::Pending(task_start))
        }
        TaskStateUnionRef::TaskRunning(running) => {
            let start_union = running
                .start()
                .map_err(|e| TaskConversionError::DecodingError(format!("start: {e}")))?;
            let task_start = task_start_from_ref_union(start_union)?;
            Ok(KernelTaskState::Prepared(task_start))
        }
    }
}

// ============================================================================
// Fork Conversion
// ============================================================================

pub(crate) fn fork_to_flatbuffer(fork: &Fork) -> Result<fb::Fork, TaskConversionError> {
    let fb_activation = activation_to_flatbuffer(&fork.activation)?;

    let (delay_nanos, has_delay) = match fork.delay {
        Some(d) => (d.as_nanos() as u64, true),
        None => (0, false),
    };

    let fb_task_id = fork.task_id.as_ref().map(name_to_stored).transpose()?;

    Ok(fb::Fork {
        player: Box::new(convert_schema::obj_to_flatbuffer_struct(&fork.player)),
        progr: Box::new(convert_schema::obj_to_flatbuffer_struct(&fork.progr)),
        parent_task_id: fork.parent_task_id as u64,
        delay_nanos,
        has_delay,
        activation: Box::new(fb_activation),
        fork_vector_offset: fork.fork_vector_offset.0 as u64,
        task_id: fb_task_id.map(Box::new),
    })
}

pub(crate) fn fork_from_ref(fb: fb::ForkRef<'_>) -> Result<Fork, TaskConversionError> {
    let activation_ref = fb
        .activation()
        .map_err(|e| TaskConversionError::DecodingError(format!("activation: {e}")))?;
    let activation = activation_from_ref(activation_ref)?;

    let has_delay = fb
        .has_delay()
        .map_err(|e| TaskConversionError::DecodingError(format!("has_delay: {e}")))?;
    let delay = if has_delay {
        let delay_nanos = fb
            .delay_nanos()
            .map_err(|e| TaskConversionError::DecodingError(format!("delay_nanos: {e}")))?;
        Some(Duration::from_nanos(delay_nanos))
    } else {
        None
    };

    let task_id = fb
        .task_id()
        .map_err(|e| TaskConversionError::DecodingError(format!("task_id: {e}")))?
        .map(|n| name_from_ref(n))
        .transpose()?;

    let player_ref = fb
        .player()
        .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;
    let player = convert_schema::obj_from_ref(player_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;

    let progr_ref = fb
        .progr()
        .map_err(|e| TaskConversionError::DecodingError(format!("progr: {e}")))?;
    let progr = convert_schema::obj_from_ref(progr_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("progr: {e}")))?;

    let parent_task_id = fb
        .parent_task_id()
        .map_err(|e| TaskConversionError::DecodingError(format!("parent_task_id: {e}")))?;

    let fork_vector_offset = fb
        .fork_vector_offset()
        .map_err(|e| TaskConversionError::DecodingError(format!("fork_vector_offset: {e}")))?;

    Ok(Fork {
        player,
        progr,
        parent_task_id: parent_task_id as usize,
        delay,
        activation,
        fork_vector_offset: Offset(fork_vector_offset as u16),
        task_id,
    })
}

// ============================================================================
// Task Conversion
// ============================================================================

/// What is saved of a suspended task, copied out of it so that it can be serialized and written
/// without holding the scheduler's lock. The VM state's programs are materialized, so it has no
/// pointers into the task's program cache.
pub struct SavedTask {
    task_id: moor_common::tasks::TaskId,
    player: Obj,
    authority_principal: Obj,
    state: KernelTaskState,
    exec_state: KernelExecState,
    max_stack_depth: usize,
    max_ticks: usize,
    max_time: Duration,
    retries: u8,
    handling_uncaught_error: bool,
    pending_exception: Option<moor_common::tasks::Exception>,
    wake_condition: fb::WakeCondition,
}

impl SavedTask {
    pub fn of(suspended_task: &KernelSuspendedTask) -> Result<Self, TaskConversionError> {
        let task = &*suspended_task.task;
        Ok(Self {
            task_id: task.task_id,
            player: task.player(),
            authority_principal: task.authority_principal(),
            state: task.state.clone(),
            exec_state: task.vm_host.snapshot_state(),
            max_stack_depth: task.vm_host.max_stack_depth,
            max_ticks: task.vm_host.max_ticks,
            max_time: task.vm_host.max_time,
            retries: task.retries,
            handling_uncaught_error: task.handling_uncaught_error,
            pending_exception: task.pending_exception.clone(),
            wake_condition: wake_condition_to_flatbuffer(&suspended_task.wake_condition)?,
        })
    }

    pub fn task_id(&self) -> moor_common::tasks::TaskId {
        self.task_id
    }

    pub fn to_flatbuffer(&self) -> Result<fb::SuspendedTask, TaskConversionError> {
        let fb_vm_host = fb::VmHost {
            task_id: self.exec_state.task_id as u64,
            max_stack_depth: self.max_stack_depth as u64,
            max_ticks: self.max_ticks as u64,
            max_time_ms: self.max_time.as_millis() as u64,
            exec_state: Box::new(vm_exec_state_to_flatbuffer(&self.exec_state)?),
        };
        let fb_pending_exception = self
            .pending_exception
            .as_ref()
            .map(exception_to_flatbuffer)
            .transpose()?;
        let fb_task = fb::Task {
            version: CURRENT_TASK_VERSION,
            task_id: self.task_id as u64,
            player: Box::new(convert_schema::obj_to_flatbuffer_struct(&self.player)),
            state: Box::new(task_state_to_flatbuffer(&self.state)?),
            vm_host: Box::new(fb_vm_host),
            perms: Box::new(convert_schema::obj_to_flatbuffer_struct(
                &self.authority_principal,
            )),
            retries: self.retries,
            // A task suspends just after committing, so a retry starts from this same state,
            // and loading rebuilds it from the VM state.
            retry_state: None,
            handling_uncaught_error: self.handling_uncaught_error,
            pending_exception: fb_pending_exception.map(Box::new),
            // Note: waiting_for_exception_handler_task removed - exception handlers no longer suspend
            waiting_for_exception_handler_task: 0,
            has_waiting_for_exception_handler_task: false,
            // Message queue is stored externally in TaskQ; not serialized with task for now.
            // On restart, message queues for suspended tasks will be empty.
            message_queue: None,
        };
        Ok(fb::SuspendedTask {
            version: CURRENT_TASK_VERSION,
            wake_condition: Box::new(self.wake_condition.clone()),
            task: Box::new(fb_task),
        })
    }
}

pub(crate) fn task_from_ref(fb: fb::TaskRef<'_>) -> Result<KernelTask, TaskConversionError> {
    let version = fb
        .version()
        .map_err(|e| TaskConversionError::DecodingError(format!("version: {e}")))?;
    if version != CURRENT_TASK_VERSION {
        return Err(TaskConversionError::DecodingError(format!(
            "Unsupported task version: {version} (expected {CURRENT_TASK_VERSION})"
        )));
    }

    let task_id = fb
        .task_id()
        .map_err(|e| TaskConversionError::DecodingError(format!("task_id: {e}")))?;

    let state_ref = fb
        .state()
        .map_err(|e| TaskConversionError::DecodingError(format!("state: {e}")))?;
    let task_state = task_state_from_ref(state_ref)?;

    let vm_host_ref = fb
        .vm_host()
        .map_err(|e| TaskConversionError::DecodingError(format!("vm_host: {e}")))?;
    let vm_host = vm_host_from_ref(vm_host_ref)?;

    // Older records carry their retry state. Newer ones retry from the state they suspended in.
    let mut retry_state = match fb
        .retry_state()
        .map_err(|e| TaskConversionError::DecodingError(format!("retry_state: {e}")))?
    {
        Some(retry_state_ref) => vm_exec_state_from_ref(retry_state_ref)?,
        None => vm_host.vm_exec_state.clone(),
    };
    retry_state.task_id = task_id as usize;

    let retries = fb
        .retries()
        .map_err(|e| TaskConversionError::DecodingError(format!("retries: {e}")))?;

    let handling_uncaught_error = fb
        .handling_uncaught_error()
        .map_err(|e| TaskConversionError::DecodingError(format!("handling_uncaught_error: {e}")))?;

    let pending_exception = fb
        .pending_exception()
        .map_err(|e| TaskConversionError::DecodingError(format!("pending_exception: {e}")))?
        .map(|e| exception_from_ref(e))
        .transpose()?;

    let player_ref = fb
        .player()
        .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;
    let player = convert_schema::obj_from_ref(player_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("player: {e}")))?;

    let authority_principal_ref = fb
        .perms()
        .map_err(|e| TaskConversionError::DecodingError(format!("perms: {e}")))?;
    let authority_principal = convert_schema::obj_from_ref(authority_principal_ref)
        .map_err(|e| TaskConversionError::DecodingError(format!("perms: {e}")))?;

    Ok(KernelTask::from_restored(
        task_id as usize,
        Instant::now(),
        player,
        task_state,
        vm_host,
        authority_principal,
        moor_common::util::BitEnum::new(),
        std::sync::Arc::new(crate::tasks::task_control::TaskControl::new()),
        retries,
        retry_state,
        handling_uncaught_error,
        pending_exception,
        TaskProgramCache::default(),
    ))
}

// ============================================================================
// SuspendedTask Conversion
// ============================================================================

/// Convert a kernel SuspendedTask to a FlatBuffer representation.
/// Note: session and result_sender fields are not serialized as they are runtime-specific.
pub fn suspended_task_to_flatbuffer(
    suspended_task: &KernelSuspendedTask,
) -> Result<fb::SuspendedTask, TaskConversionError> {
    SavedTask::of(suspended_task)?.to_flatbuffer()
}

/// Convert a FlatBuffer SuspendedTaskRef directly to a kernel SuspendedTask without copying.
pub fn suspended_task_from_ref(
    fb: fb::SuspendedTaskRef<'_>,
) -> Result<KernelSuspendedTask, TaskConversionError> {
    use moor_common::tasks::NoopClientSession;
    use std::sync::Arc;

    let version = fb
        .version()
        .map_err(|e| TaskConversionError::DecodingError(format!("version: {e}")))?;
    if version != CURRENT_TASK_VERSION {
        return Err(TaskConversionError::DecodingError(format!(
            "Unsupported suspended task version: {version} (expected {CURRENT_TASK_VERSION})"
        )));
    }

    let wake_condition_ref = fb
        .wake_condition()
        .map_err(|e| TaskConversionError::DecodingError(format!("wake_condition: {e}")))?;
    let wake_condition = wake_condition_from_ref(wake_condition_ref)?;

    let task_ref = fb
        .task()
        .map_err(|e| TaskConversionError::DecodingError(format!("task: {e}")))?;
    let task = Box::new(task_from_ref(task_ref)?);

    Ok(KernelSuspendedTask {
        enqueued_at: Timestamp::now(),
        wake_condition,
        task,
        session: Arc::new(NoopClientSession::new()),
        result_sender: None,
        timer_generation: 0,
    })
}

// ============================================================================
// Native schedules (ScheduleQ entries)
// ============================================================================

fn epoch_nanos(t: Option<SystemTime>) -> u64 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn from_epoch_nanos(n: u64) -> Option<SystemTime> {
    if n == 0 {
        None
    } else {
        Some(UNIX_EPOCH + Duration::from_nanos(n))
    }
}

/// Encode a live schedule entry for the tasks database.
pub fn schedule_to_flatbuffer(e: &ScheduleEntry) -> Result<fb::Schedule, TaskConversionError> {
    let args: Result<Vec<_>, _> = e.args.iter().map(|v| var_to_db_flatbuffer(&v)).collect();
    let args = args
        .map_err(|e| TaskConversionError::VarError(format!("Error encoding schedule args: {e}")))?;
    let state = match &e.options.state {
        Some(v) => Some(Box::new(var_to_db_flatbuffer(v).map_err(|e| {
            TaskConversionError::VarError(format!("Error encoding schedule state: {e}"))
        })?)),
        None => None,
    };
    let (kind, interval_nanos) = match e.kind {
        ScheduleKind::At => ("at", 0),
        ScheduleKind::Every { interval } => ("every", interval.as_nanos() as u64),
    };
    let catchup = match e.options.catchup {
        CatchupPolicy::Skip => "skip",
        CatchupPolicy::Once => "once",
        CatchupPolicy::All => "all",
    };
    let overlap = match e.options.overlap {
        OverlapPolicy::Skip => "skip",
        OverlapPolicy::Queue => "queue",
        OverlapPolicy::Concurrent => "concurrent",
    };
    Ok(fb::Schedule {
        version: 1,
        schedule_id: e.id,
        target: Box::new(convert_schema::obj_to_flatbuffer_struct(&e.target)),
        verb: Box::new(convert_schema::symbol_to_flatbuffer_struct(&e.verb)),
        args,
        authority_principal: Box::new(convert_schema::obj_to_flatbuffer_struct(
            &e.authority_principal,
        )),
        owner: Box::new(convert_schema::obj_to_flatbuffer_struct(&e.owner)),
        kind: kind.to_string(),
        interval_nanos,
        adaptive: e.options.adaptive,
        catchup: catchup.to_string(),
        overlap: overlap.to_string(),
        jitter_nanos: e.options.jitter.as_nanos() as u64,
        max_faults: e.options.max_faults.unwrap_or(0),
        pass_elapsed: e.options.pass_elapsed,
        state,
        has_player: e.options.player.is_some(),
        player: e
            .options
            .player
            .as_ref()
            .map(|p| Box::new(convert_schema::obj_to_flatbuffer_struct(p))),
        created_at_nanos: epoch_nanos(Some(e.created_at)),
        next_run_nanos: epoch_nanos(e.next_run),
        scheduled_deadline_nanos: epoch_nanos(e.scheduled_deadline),
        last_run_nanos: epoch_nanos(e.last_run),
        run_count: e.run_count,
        fault_count: e.fault_count,
        consecutive_faults: e.consecutive_faults,
        missed_count: e.missed_count,
        overlap_count: e.overlap_count,
        interval_clamped: e.interval_clamped,
        running: Some(
            e.running
                .iter()
                .map(|firing| fb::ScheduleFiring {
                    task_id: firing.task as u64,
                    deadline_nanos: epoch_nanos(Some(firing.deadline)),
                    started_at_nanos: epoch_nanos(Some(firing.started_at)),
                })
                .collect(),
        ),
        queued_firing: e.queued_firing,
    })
}

/// Decode a persisted schedule. The result still needs `ScheduleQ::load`.
pub fn schedule_from_ref(s: fb::ScheduleRef<'_>) -> Result<ScheduleEntry, TaskConversionError> {
    fn dec<T, E: std::fmt::Display>(r: Result<T, E>, what: &str) -> Result<T, TaskConversionError> {
        r.map_err(|e| TaskConversionError::DecodingError(format!("schedule {what}: {e}")))
    }
    fn obj<E: std::fmt::Display>(
        r: Result<fb_common::ObjRef<'_>, E>,
        what: &str,
    ) -> Result<Obj, TaskConversionError> {
        let r = dec(r, what)?;
        convert_schema::obj_from_ref(r)
            .map_err(|e| TaskConversionError::DecodingError(format!("schedule {what}: {e}")))
    }

    let id = dec(s.schedule_id(), "schedule_id")?;
    let target = obj(s.target(), "target")?;
    let verb = convert_schema::symbol_from_ref(dec(s.verb(), "verb")?)
        .map_err(|e| TaskConversionError::DecodingError(format!("schedule verb: {e}")))?;
    let args_vec = dec(s.args(), "args")?;
    let args: Result<Vec<_>, TaskConversionError> = args_vec
        .iter()
        .map(|v| {
            let v = dec(v, "arg")?;
            var_from_db_flatbuffer_ref(v)
                .map_err(|e| TaskConversionError::VarError(format!("schedule arg: {e}")))
        })
        .collect();
    let args = moor_var::List::mk_list(&args?);
    let authority_principal = obj(s.authority_principal(), "authority_principal")?;
    let owner = obj(s.owner(), "owner")?;

    let kind = match dec(s.kind(), "kind")? {
        "at" => ScheduleKind::At,
        "every" => ScheduleKind::Every {
            interval: Duration::from_nanos(dec(s.interval_nanos(), "interval_nanos")?),
        },
        other => {
            return Err(TaskConversionError::DecodingError(format!(
                "schedule kind: unknown {other:?}"
            )));
        }
    };
    let catchup = match dec(s.catchup(), "catchup")? {
        "skip" => CatchupPolicy::Skip,
        "once" => CatchupPolicy::Once,
        "all" => CatchupPolicy::All,
        other => {
            return Err(TaskConversionError::DecodingError(format!(
                "schedule catchup: unknown {other:?}"
            )));
        }
    };
    let overlap = match dec(s.overlap(), "overlap")? {
        "skip" => OverlapPolicy::Skip,
        "queue" => OverlapPolicy::Queue,
        "concurrent" => OverlapPolicy::Concurrent,
        other => {
            return Err(TaskConversionError::DecodingError(format!(
                "schedule overlap: unknown {other:?}"
            )));
        }
    };
    let state = match dec(s.state(), "state")? {
        Some(v) => Some(
            var_from_db_flatbuffer_ref(v)
                .map_err(|e| TaskConversionError::VarError(format!("schedule state: {e}")))?,
        ),
        None => None,
    };
    let player = if dec(s.has_player(), "has_player")? {
        match dec(s.player(), "player")? {
            Some(p) => Some(convert_schema::obj_from_ref(p).map_err(|e| {
                TaskConversionError::DecodingError(format!("schedule player: {e}"))
            })?),
            None => None,
        }
    } else {
        None
    };
    let max_faults = match dec(s.max_faults(), "max_faults")? {
        0 => None,
        n => Some(n),
    };
    let options = ScheduleOptions {
        adaptive: dec(s.adaptive(), "adaptive")?,
        catchup,
        overlap,
        jitter: Duration::from_nanos(dec(s.jitter_nanos(), "jitter_nanos")?),
        max_faults,
        pass_elapsed: dec(s.pass_elapsed(), "pass_elapsed")?,
        state,
        persist: true,
        player,
    };

    let mut entry = ScheduleEntry::from_persisted(
        id,
        target,
        verb,
        args,
        authority_principal,
        owner,
        kind,
        options,
        from_epoch_nanos(dec(s.created_at_nanos(), "created_at_nanos")?).unwrap_or(UNIX_EPOCH),
        from_epoch_nanos(dec(s.next_run_nanos(), "next_run_nanos")?),
        from_epoch_nanos(dec(
            s.scheduled_deadline_nanos(),
            "scheduled_deadline_nanos",
        )?),
        from_epoch_nanos(dec(s.last_run_nanos(), "last_run_nanos")?),
        dec(s.run_count(), "run_count")?,
        dec(s.fault_count(), "fault_count")?,
        dec(s.consecutive_faults(), "consecutive_faults")?,
        dec(s.missed_count(), "missed_count")?,
        dec(s.overlap_count(), "overlap_count")?,
        dec(s.interval_clamped(), "interval_clamped")?,
    );
    if let Some(running) = dec(s.running(), "running")? {
        for firing in running {
            let firing = dec(firing, "firing")?;
            entry.running.push(RunningFiring {
                task: dec(firing.task_id(), "firing task_id")? as usize,
                deadline: UNIX_EPOCH
                    + Duration::from_nanos(dec(firing.deadline_nanos(), "firing deadline")?),
                started_at: UNIX_EPOCH
                    + Duration::from_nanos(dec(firing.started_at_nanos(), "firing started_at")?),
            });
        }
    }
    entry.queued_firing = dec(s.queued_firing(), "queued_firing")?;
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::task_program_cache::ProgramSlot;
    use moor_compiler::{CompileOptions, compile};
    use moor_var::{
        NOTHING, SYSTEM_OBJECT, v_empty_list, v_empty_str, v_list, v_obj, v_symbol_str,
    };

    #[test]
    fn slot_backed_moo_frame_serializes_without_materialization() {
        let program = compile("return 1;", CompileOptions::default()).unwrap();
        let boxed_program = Box::new(program);
        let slot = ProgramSlot {
            // SAFETY: boxed_program remains alive until after the slot-backed frame serializes.
            program_ptr: unsafe { moor_vm::CachedProgramPtr::from_program(boxed_program.as_ref()) },
            global_width: boxed_program.var_names().global_width(),
            main_max_stack: boxed_program.main_max_stack(),
            main_max_scope_depth: boxed_program.main_max_scope_depth(),
        };

        let frame = KernelMooStackFrame::new_with_all_globals_from_slot(
            slot,
            v_obj(SYSTEM_OBJECT),
            v_obj(SYSTEM_OBJECT),
            v_obj(NOTHING),
            v_symbol_str(moor_var::Symbol::mk("test")),
            v_empty_list(),
            v_empty_str(),
        );
        let serialized = moo_stack_frame_to_flatbuffer(&frame);
        assert!(serialized.is_ok());
    }

    fn round_trip_scope(scope: &KernelScopeType) -> KernelScopeType {
        use planus::{ReadAsRoot, WriteAsOffset};

        let stored = scope_type_to_flatbuffer(scope).unwrap();
        let mut builder = planus::Builder::new();
        let offset = stored.prepare(&mut builder);
        let bytes = builder.finish(offset, None);
        scope_type_from_ref(fb::ScopeTypeRef::read_as_root(bytes).unwrap()).unwrap()
    }

    #[test]
    fn a_restored_map_loop_finds_its_place_from_the_key() {
        let key = |n: i64| moor_var::v_int(n);
        let map = moor_var::v_map(&[(key(10), key(1)), (key(20), key(2)), (key(30), key(3))]);
        // The stored position disagrees with the stored key, as it would if the keys came back
        // in another order. The key decides. A list has no key, so its position stands.
        for (sequence, current_key, stored_index, expected_index) in [
            (map.clone(), Some(key(20)), 1, 2),
            (map.clone(), Some(key(30)), 0, 3),
            (map.clone(), None, 0, 0),
            (moor_var::v_list(&[key(1), key(2)]), None, 1, 1),
        ] {
            let scope = KernelScopeType::ForSequence {
                sequence,
                current_index: stored_index,
                current_key,
                value_bind: Name(0, 0, 0),
                key_bind: None,
                end_label: Label(0),
            };
            let restored = round_trip_scope(&scope);
            let KernelScopeType::ForSequence { current_index, .. } = restored else {
                panic!("expected a for-sequence scope");
            };
            assert_eq!(current_index, expected_index);
        }
    }

    #[test]
    fn restored_object_key_loop_visits_negative_key_after_zero() {
        // A saved loop over [#0 -> 1, #-1 -> 2] has already visited #0.
        let scope = KernelScopeType::ForSequence {
            sequence: moor_var::v_map(&[
                (v_obj(SYSTEM_OBJECT), v_int(1)),
                (v_obj(NOTHING), v_int(2)),
            ]),
            current_index: 1,
            current_key: Some(v_obj(SYSTEM_OBJECT)),
            value_bind: Name(0, 0, 0),
            key_bind: Some(Name(1, 0, 0)),
            end_label: Label(0),
        };
        let restored = round_trip_scope(&scope);
        let KernelScopeType::ForSequence {
            sequence,
            current_index,
            ..
        } = restored
        else {
            panic!("expected a for-sequence scope");
        };
        let remaining: Vec<_> = sequence
            .as_map()
            .unwrap()
            .iter()
            .skip(current_index)
            .collect();
        assert_eq!(remaining, [(v_obj(NOTHING), v_int(2))]);
    }

    #[test]
    fn a_frame_stored_between_taking_a_variable_and_storing_it_resumes() {
        use planus::{ReadAsRoot, WriteAsOffset};
        let program = compile(
            "x = {1, 2}; x = {@x, 3}; return x;",
            CompileOptions::default(),
        )
        .unwrap();
        let x = program.find_var("x");
        let taken_at = program
            .main_vector()
            .iter()
            .position(|op| {
                matches!(
                    op,
                    moor_compiler::Op::PushClear(_) | moor_compiler::Op::PushClearScope0Local(_)
                )
            })
            .expect("the append should take `x` out of its variable");

        let mut frame = KernelMooStackFrame::new(program);
        let this = moor_var::v_obj(moor_var::SYSTEM_OBJECT);
        let context = moor_vm::FrameExecutionContext::new(
            TaskPermissions::new(moor_var::SYSTEM_OBJECT, BitEnum::default()),
            moor_var::SYSTEM_OBJECT,
            &this,
            moor_var::Symbol::mk("test"),
            moor_var::SYSTEM_OBJECT,
        );
        let run = |frame: &mut KernelMooStackFrame, ticks| {
            let mut used = 0;
            moor_vm::moo_frame_execute(
                &mut crate::vm::kernel_host::KernelHost,
                ticks,
                &mut used,
                &context,
                frame,
                &Default::default(),
            )
        };
        assert!(matches!(
            run(&mut frame, taken_at + 1),
            moor_vm::ExecutionResult::More
        ));
        // The list is on the stack and the variable is empty.
        assert!(frame.get_env(&x).is_none());

        let stored = moo_stack_frame_to_flatbuffer(&frame).unwrap();
        let mut builder = planus::Builder::new();
        let offset = stored.prepare(&mut builder);
        let bytes = builder.finish(offset, None);
        let mut restored =
            moo_stack_frame_from_ref(fb::MooStackFrameRef::read_as_root(bytes).unwrap()).unwrap();
        assert!(restored.get_env(&x).is_none());

        let expected =
            moor_var::v_list(&[moor_var::v_int(1), moor_var::v_int(2), moor_var::v_int(3)]);
        for frame in [&mut frame, &mut restored] {
            match run(frame, 1000) {
                moor_vm::ExecutionResult::Return(value)
                | moor_vm::ExecutionResult::Complete(value) => assert_eq!(value, expected),
                other => panic!("expected the frame to return, got {other:?}"),
            }
        }
    }

    #[test]
    fn suspended_frame_restores_pending_and_active_static_handlers() {
        use planus::{ReadAsRoot, WriteAsOffset};
        let literal =
            KernelCatchType::Errors(vec![moor_var::E_DIV.into(), moor_var::E_PERM.into()]);
        // Each guard's scope is entered by the instruction at the given tick.
        for (source, ticks_to_scope, kind, expected_catch) in [
            (
                "return `1 ! E_DIV, E_PERM => 0';",
                6,
                moor_vm::ScopeKind::LiteralCatch,
                literal,
            ),
            (
                "return `1 ! ANY => 0';",
                3,
                moor_vm::ScopeKind::AnyCatch,
                KernelCatchType::Any,
            ),
            (
                "c = E_DIV; return `1 ! c => 0';",
                6,
                moor_vm::ScopeKind::ListCatch,
                KernelCatchType::Errors(vec![moor_var::E_DIV.into()]),
            ),
        ] {
            let program = compile(source, CompileOptions::default()).unwrap();
            let handler = program
                .main_vector()
                .iter()
                .find_map(|op| match op {
                    moor_compiler::Op::PushCatchLabel(label) => Some(*label),
                    _ => None,
                })
                .unwrap();
            // A second handler, still pending when the frame is stored.
            let (pending, expected_pending) = match program.0.literal_catches.at(None, 0) {
                Some((_, arm)) => (arm.handler.0.clone(), expected_catch.clone()),
                None => (KernelCatchType::Any, KernelCatchType::Any),
            };
            let mut frame = KernelMooStackFrame::new(program);
            let this = moor_var::v_obj(moor_var::SYSTEM_OBJECT);
            let context = moor_vm::FrameExecutionContext::new(
                TaskPermissions::new(moor_var::SYSTEM_OBJECT, BitEnum::default()),
                moor_var::SYSTEM_OBJECT,
                &this,
                moor_var::Symbol::mk("test"),
                moor_var::SYSTEM_OBJECT,
            );
            let mut ticks = 0;
            assert!(matches!(
                moor_vm::moo_frame_execute(
                    &mut crate::vm::kernel_host::KernelHost,
                    ticks_to_scope,
                    &mut ticks,
                    &context,
                    &mut frame,
                    &Default::default(),
                ),
                moor_vm::ExecutionResult::More
            ));
            assert_eq!(frame.scope_stack[0].kind, kind);
            frame.push_catch(pending, handler);

            let stored = moo_stack_frame_to_flatbuffer(&frame).unwrap();
            let mut builder = planus::Builder::new();
            let offset = stored.prepare(&mut builder);
            let bytes = builder.finish(offset, None);
            let restored =
                moo_stack_frame_from_ref(fb::MooStackFrameRef::read_as_root(bytes).unwrap())
                    .unwrap();
            assert_eq!(restored.catch_stack(), [(expected_pending, handler)]);
            assert_eq!(
                restored.scope_type(&restored.scope_stack[0]),
                KernelScopeType::TryCatch(std::iter::once((expected_catch, handler)).collect())
            );
        }
    }

    fn grant_samples() -> Vec<CapabilityGrant> {
        let obj = Obj::mk_id(7);
        let prop = moor_var::Symbol::mk("secret");
        let verb = uuid::Uuid::new_v4();
        let builtin = moor_var::Symbol::mk("server_log");
        vec![
            CapabilityGrant::ObjectRead(obj),
            CapabilityGrant::ObjectWrite(obj),
            CapabilityGrant::ObjectRename(obj),
            CapabilityGrant::ObjectMove(obj),
            CapabilityGrant::ObjectRecycle(obj),
            CapabilityGrant::ObjectChparent(obj),
            CapabilityGrant::PropertyRead { obj, prop },
            CapabilityGrant::PropertyWrite { obj, prop },
            CapabilityGrant::PropertyDefine(obj),
            CapabilityGrant::PropertyDelete { obj, prop },
            CapabilityGrant::VerbRead { obj, verb },
            CapabilityGrant::VerbWrite { obj, verb },
            CapabilityGrant::VerbProgram { obj, verb },
            CapabilityGrant::VerbAdd(obj),
            CapabilityGrant::VerbCall { obj, verb },
            CapabilityGrant::ObjectList,
            CapabilityGrant::BuiltinCall(builtin),
        ]
    }

    fn activation_with_grants(grants: CapabilityGrants) -> KernelActivation {
        KernelActivation::from_parts(
            KernelFrame::Bf(KernelBuiltinFrame::from_parts(
                moor_compiler::BuiltinId(0),
                moor_var::List::mk_list(&[]),
                None,
                None,
                None,
            )),
            v_obj(SYSTEM_OBJECT),
            SYSTEM_OBJECT,
            moor_var::Symbol::mk("test"),
            moor_common::model::ResolvedVerb::new(
                uuid::Uuid::new_v4(),
                SYSTEM_OBJECT,
                SYSTEM_OBJECT,
                BitEnum::default(),
                moor_common::model::VerbArgsSpec::this_none_this(),
            ),
            TaskPermissions::with_grants(SYSTEM_OBJECT, BitEnum::default(), grants),
        )
    }

    fn roundtrip_activation(activation: &KernelActivation) -> KernelActivation {
        use planus::{ReadAsRoot, WriteAsOffset};
        let fb_activation = activation_to_flatbuffer(activation).unwrap();
        let mut builder = planus::Builder::new();
        let offset = fb_activation.prepare(&mut builder);
        let bytes = builder.finish(offset, None);
        let fb_ref = fb::ActivationRef::read_as_root(bytes).unwrap();
        activation_from_ref(fb_ref).unwrap()
    }

    #[test]
    fn capability_grants_roundtrip_through_flatbuffer() {
        use planus::{ReadAsRoot, WriteAsOffset};

        for expected in grant_samples() {
            let fb_grant = capability_grant_to_flatbuffer(expected);
            let mut builder = planus::Builder::new();
            let offset = fb_grant.prepare(&mut builder);
            let bytes = builder.finish(offset, None);
            let grant_ref = fb::CapabilityGrantRef::read_as_root(bytes).unwrap();
            let restored = capability_grant_from_ref(grant_ref).unwrap();
            assert_eq!(restored, expected);
        }
    }

    fn roundtrip_exec_state(state: &KernelExecState) -> KernelExecState {
        use planus::{ReadAsRoot, WriteAsOffset};
        let fb_state = vm_exec_state_to_flatbuffer(state).unwrap();
        let mut builder = planus::Builder::new();
        let offset = fb_state.prepare(&mut builder);
        let bytes = builder.finish(offset, None);
        let fb_ref = fb::VmExecStateRef::read_as_root(bytes).unwrap();
        vm_exec_state_from_ref(fb_ref).unwrap()
    }

    #[test]
    fn root_caller_perms_survives_flatbuffer_roundtrip() {
        let mut state = KernelExecState::new(1, 1000);
        assert_eq!(roundtrip_exec_state(&state).root_caller_perms, NOTHING);
        state.root_caller_perms = Obj::mk_id(42);
        assert_eq!(
            roundtrip_exec_state(&state).root_caller_perms,
            Obj::mk_id(42)
        );
    }

    #[test]
    fn task_local_survives_flatbuffer_roundtrip() {
        let mut state = KernelExecState::new(1, 1000);
        assert_eq!(roundtrip_exec_state(&state).task_local, None);
        let value = v_list(&[v_str("secret"), v_int(1)]);
        state.task_local = Some(value.clone());
        assert_eq!(roundtrip_exec_state(&state).task_local, Some(value));
    }

    #[test]
    fn exec_state_saved_without_task_local_field_loads_as_unset() {
        use planus::{ReadAsRoot, WriteAsOffset};

        // Encode the table as it was before the field existed: only its earlier fields, leaving
        // task_local out of the vtable.
        let mut builder = planus::Builder::new();
        let activations: Vec<fb::Activation> = Vec::new();
        let offset = fb::VmExecState::builder()
            .activation_stack(activations)
            .tick_count(7u64)
            .start_time_nanos_as_default()
            .root_caller_perms_as_null()
            .task_local_as_null()
            .prepare(&mut builder);
        let bytes = builder.finish(offset, None);
        let fb_ref = fb::VmExecStateRef::read_as_root(bytes).unwrap();
        assert!(fb_ref.task_local().unwrap().is_none());

        let restored = vm_exec_state_from_ref(fb_ref).unwrap();
        assert_eq!(restored.tick_count, 7);
        assert_eq!(restored.task_local, None);
    }

    #[test]
    fn activation_grants_survive_flatbuffer_roundtrip() {
        let grants = CapabilityGrants::from_vec(grant_samples());
        let activation = activation_with_grants(grants.clone());
        let restored = roundtrip_activation(&activation);
        assert_eq!(restored.authority_grants(), &grants);
    }

    #[test]
    fn activation_without_grants_roundtrips_to_empty() {
        let activation = activation_with_grants(CapabilityGrants::empty());
        let restored = roundtrip_activation(&activation);
        assert!(restored.authority_grants().is_empty());
    }

    #[test]
    fn native_frames_survive_flatbuffer_roundtrip() {
        let frame = KernelNativeFrame {
            program: moor_var::program::NativeProgram {
                library: moor_var::Symbol::mk("terrain"),
                function: moor_var::Symbol::mk("columns"),
            },
            caller: v_obj(Obj::mk_id(7)),
            args: moor_var::List::mk_list(&[v_int(1), v_str("two")]),
            step: 3,
            state: Some(v_str("carried")),
            return_value: Some(v_int(42)),
            parsing: vec![
                v_str("apple with knife"),
                v_obj(Obj::mk_id(17)),
                v_str("apple"),
                v_str("with"),
                v_obj(Obj::mk_id(18)),
                v_str("knife"),
            ],
        };
        let mut activation = activation_with_grants(CapabilityGrants::empty());
        activation.frame = KernelFrame::Native(frame.clone());
        let restored = roundtrip_activation(&activation);
        let KernelFrame::Native(restored) = restored.frame else {
            panic!("Expected a native frame back");
        };
        assert_eq!(restored, frame);

        // A frame that has carried nothing yet.
        let first = KernelNativeFrame {
            state: None,
            return_value: None,
            step: 0,
            ..frame
        };
        activation.frame = KernelFrame::Native(first.clone());
        let KernelFrame::Native(restored) = roundtrip_activation(&activation).frame else {
            panic!("Expected a native frame back");
        };
        assert_eq!(restored, first);
    }
}
