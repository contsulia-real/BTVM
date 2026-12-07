//! Place-based TCIM-MIR for Tril v0.1 (§7, P3-A2: field projections, indirect ABI, sret).

use std::fmt;

use btvm::btf::DecodedFloat;

use crate::ast::{BinaryOp, ParamMode, UnaryOp};
use crate::hir::FuncId;
use crate::types::{FuncTypeId, IfaceId, Type, TypeRegistry, VtableId};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BlockId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct LocalId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PlaceRoot {
    Local(LocalId),
    IndirectLocal(LocalId),
    Param(usize),
    IndirectParam(usize),
    SretPtr,
    ReturnSlot,
    Global(usize),
}

/// Memory location in BTVM's TCIM storage model (root slot + Trit field projection).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Place {
    pub root: PlaceRoot,
    pub offset_trits: i64,
    pub ty: Type,
}

impl Place {
    pub const fn local(id: LocalId, ty: Type) -> Self {
        Self {
            root: PlaceRoot::Local(id),
            offset_trits: 0,
            ty,
        }
    }

    pub const fn indirect_local(id: LocalId, ty: Type) -> Self {
        Self {
            root: PlaceRoot::IndirectLocal(id),
            offset_trits: 0,
            ty,
        }
    }

    pub const fn param(idx: usize, ty: Type) -> Self {
        Self {
            root: PlaceRoot::Param(idx),
            offset_trits: 0,
            ty,
        }
    }

    pub const fn indirect_param(idx: usize, ty: Type) -> Self {
        Self {
            root: PlaceRoot::IndirectParam(idx),
            offset_trits: 0,
            ty,
        }
    }

    pub const fn sret_ptr(ty: Type) -> Self {
        Self {
            root: PlaceRoot::SretPtr,
            offset_trits: 0,
            ty,
        }
    }

    pub const fn return_slot(ty: Type) -> Self {
        Self {
            root: PlaceRoot::ReturnSlot,
            offset_trits: 0,
            ty,
        }
    }

    pub const fn global(idx: usize, ty: Type) -> Self {
        Self {
            root: PlaceRoot::Global(idx),
            offset_trits: 0,
            ty,
        }
    }

    pub const fn project(self, delta: i64, ty: Type) -> Self {
        Self {
            root: self.root,
            offset_trits: self.offset_trits + delta,
            ty,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MirVtable {
    pub id: VtableId,
    pub label: String,
    pub methods: Vec<FuncId>,
}

#[derive(Clone, Debug)]
pub struct IfaceCallLayout {
    pub has_sret: bool,
    pub return_type: Type,
    pub self_fp_offset: i64,
    pub params: Vec<MirParam>,
    pub target_offset: i64,
    pub total_io_size: i64,
}

pub fn compute_iface_call_layout(
    types: &TypeRegistry,
    iface_id: IfaceId,
    method_idx: usize,
) -> IfaceCallLayout {
    let mdef = &types.ifaces[iface_id.0].methods[method_idx];
    let has_sret = mdef.return_type.is_composite();
    let mut off = if has_sret {
        81
    } else {
        54 + i64::from(types.width_trits(mdef.return_type))
    };
    let self_fp_offset = off;
    off += 27;
    let mut params = Vec::with_capacity(mdef.params.len());
    for &(pmode, pty) in &mdef.params {
        let is_indirect = pmode == ParamMode::Var || pty.is_composite();
        let slot_w = if is_indirect {
            27
        } else {
            i64::from(types.width_trits(pty))
        };
        params.push(MirParam {
            name: String::new(),
            ty: pty,
            is_indirect,
            fp_offset: off,
        });
        off += slot_w;
    }
    let target_offset = off;
    IfaceCallLayout {
        has_sret,
        return_type: mdef.return_type,
        self_fp_offset,
        params,
        target_offset,
        total_io_size: target_offset + 27,
    }
}

pub fn compute_func_call_layout(types: &TypeRegistry, func_ty: FuncTypeId) -> IfaceCallLayout {
    let fdef = types.func_type_def(func_ty);
    let has_sret = fdef.return_type.is_composite();
    let mut off = if has_sret {
        81
    } else {
        54 + i64::from(types.width_trits(fdef.return_type))
    };
    let self_fp_offset = off;
    off += 27;
    let mut params = Vec::with_capacity(fdef.params.len());
    for &(pmode, pty) in &fdef.params {
        let is_indirect = pmode == ParamMode::Var || pty.is_composite();
        let slot_w = if is_indirect {
            27
        } else {
            i64::from(types.width_trits(pty))
        };
        params.push(MirParam {
            name: String::new(),
            ty: pty,
            is_indirect,
            fp_offset: off,
        });
        off += slot_w;
    }
    let target_offset = off;
    IfaceCallLayout {
        has_sret,
        return_type: fdef.return_type,
        self_fp_offset,
        params,
        target_offset,
        total_io_size: target_offset + 27,
    }
}

#[derive(Clone, Debug)]
pub struct MirProgram {
    pub types: TypeRegistry,
    pub globals: Vec<MirGlobal>,
    pub vtables: Vec<MirVtable>,
    pub funcs: Vec<MirFunc>,
    pub main_id: FuncId,
}

#[derive(Clone, Debug)]
pub struct MirGlobal {
    pub name: String,
    pub ty: Type,
    pub extern_link: Option<crate::ast::ExternLink>,
}

#[derive(Clone, Debug)]
pub struct MirLocal {
    pub id: LocalId,
    pub name: String,
    pub ty: Type,
    /// Negative offset magnitude from FP (slot occupies `[FP - fp_neg_offset .. FP - fp_neg_offset + width)`).
    pub fp_neg_offset: i64,
}

#[derive(Clone, Debug)]
pub struct MirParam {
    pub name: String,
    pub ty: Type,
    pub is_indirect: bool,
    pub fp_offset: i64,
}

#[derive(Clone, Debug)]
pub struct MirFunc {
    pub id: FuncId,
    pub symbol: String,
    pub has_sret: bool,
    pub params: Vec<MirParam>,
    pub return_type: Type,
    pub io_size: i64,
    pub locals: Vec<MirLocal>,
    pub locals_trits: i64,
    pub blocks: Vec<BasicBlock>,
    pub extern_link: Option<crate::ast::ExternLink>,
    pub source_file: Option<String>,
    pub source_line: u32,
}

#[derive(Clone, Debug)]
pub struct BasicBlock {
    pub id: BlockId,
    pub stmts: Vec<MirStmt>,
    pub term: MirTerm,
}

#[derive(Clone, Copy, Debug)]
pub enum CallArg {
    ByValue(Place),
    ByAddr(Place),
}

#[derive(Clone, Debug)]
pub enum MirAsmPart {
    Raw(String),
    PlaceAddr(Place),
    IndirectPtrPlace(Place),
}

#[derive(Clone, Debug)]
pub enum MirStmt {
    ConstString {
        dst: Place,
        bytes: Vec<u8>,
    },
    SysMemMap {
        sys_buf: Place,
        dst_addr: Place,
        dst_status: Place,
        len_trits: Place,
    },
    SysMemUnmap {
        sys_buf: Place,
        addr: Place,
        len_trits: Place,
    },
    StderrWriteAndTrap {
        sys_buf: Place,
        data_addr: Place,
        len: Place,
        trap_code: i64,
    },
    CopyDynamic {
        dst_addr: Place,
        src_addr: Place,
        len_trits: Place,
    },
    DynamicBoundsCheck {
        index: Place,
        len: Place,
    },
    DynamicIndexAddr {
        dst_ptr: Place,
        data_addr: Place,
        index: Place,
        stride_trits: u32,
    },
    LifetimeStart(LocalId),
    SourceLine(u32),
    AddrOf {
        dst: Place,
        src: Place,
    },
    PtrOffset {
        dst: Place,
        ptr: Place,
        count: Place,
        stride_trits: u32,
    },
    AsmBlock {
        parts: Vec<MirAsmPart>,
        touched_places: Vec<Place>,
    },
    BoundsCheck {
        index: Place,
        len: u32,
    },
    IndexAddr {
        dst_ptr: Place,
        base: Place,
        index: Place,
        stride_trits: u32,
    },
    ConstInt {
        dst: Place,
        value: i64,
    },
    ConstTrit {
        dst: Place,
        value: i8,
    },
    ConstBool {
        dst: Place,
        value: bool,
    },
    ConstFloat {
        dst: Place,
        value: DecodedFloat,
    },
    ZeroRange {
        dst: Place,
        offset_trits: i64,
        len_trits: u32,
    },
    Copy {
        dst: Place,
        src: Place,
    },
    WidenInt {
        dst: Place,
        src: Place,
    },
    NarrowInt {
        dst: Place,
        src: Place,
    },
    IntToFloat {
        dst: Place,
        src: Place,
    },
    FloatToInt {
        dst: Place,
        src: Place,
    },
    FloatCvt {
        dst: Place,
        src: Place,
    },
    BoolToTrit {
        dst: Place,
        src: Place,
    },
    Unary {
        dst: Place,
        op: UnaryOp,
        src: Place,
    },
    Cmp3 {
        dst: Place,
        lhs: Place,
        rhs: Place,
    },
    Binary {
        dst: Place,
        op: BinaryOp,
        lhs: Place,
        rhs: Place,
    },
    VecFillConstInt {
        dst: Place,
        value: i64,
        elem_ty: Type,
        len: u32,
    },
    VecFillConstTrit {
        dst: Place,
        value: i8,
        len: u32,
    },
    VecFillConstBool {
        dst: Place,
        value: bool,
        len: u32,
    },
    VecRepeatCopy {
        dst: Place,
        elem: Place,
        elem_width_trits: u32,
        len: u32,
    },
    VecUnary {
        dst: Place,
        op: UnaryOp,
        src: Place,
        elem_ty: Type,
        len: u32,
    },
    VecBinary {
        dst: Place,
        op: BinaryOp,
        lhs: Place,
        rhs: Place,
        elem_ty: Type,
        len: u32,
    },
    VecSum {
        dst: Place,
        src: Place,
        elem_ty: Type,
        len: u32,
    },
    ListSum {
        dst: Place,
        data_addr: Place,
        len: Place,
        elem_ty: Type,
    },
    VecDot {
        dst: Place,
        lhs: Place,
        rhs: Place,
        elem_ty: Type,
        len: u32,
    },
    VecTDot {
        dst: Place,
        int_vec: Place,
        trit_vec: Place,
        elem_ty: Type,
        len: u32,
    },
    VecSelect3 {
        dst: Place,
        mask: Place,
        neg: Place,
        zero: Place,
        pos: Place,
        elem_ty: Type,
        len: u32,
    },
    VtableAddr {
        dst: Place,
        vtable_id: VtableId,
    },
    FuncAddr {
        dst: Place,
        func: FuncId,
    },
    IfaceCall {
        dst: Option<Place>,
        receiver: Place,
        iface_id: IfaceId,
        method_idx: usize,
        args: Vec<CallArg>,
    },
    ClosureCall {
        dst: Option<Place>,
        callee: Place,
        func_ty: FuncTypeId,
        args: Vec<CallArg>,
    },
    Call {
        dst: Option<Place>,
        func: FuncId,
        args: Vec<CallArg>,
    },
}

#[derive(Clone, Debug)]
pub enum MirTerm {
    Goto(BlockId),
    BranchBool {
        cond: Place,
        true_bb: BlockId,
        false_bb: BlockId,
    },
    BranchTrit {
        scrutinee: Place,
        neg_bb: BlockId,
        zero_bb: BlockId,
        pos_bb: BlockId,
    },
    BranchCmp {
        lhs: Place,
        rhs: Place,
        lt_bb: BlockId,
        eq_bb: BlockId,
        gt_bb: BlockId,
    },
    BranchSign {
        src: Place,
        lt_bb: BlockId,
        eq_bb: BlockId,
        gt_bb: BlockId,
    },
    Return,
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.root {
            PlaceRoot::Local(id) => write!(f, "_l{}", id.0)?,
            PlaceRoot::IndirectLocal(id) => write!(f, "*_l{}", id.0)?,
            PlaceRoot::Param(i) => write!(f, "_p{i}")?,
            PlaceRoot::IndirectParam(i) => write!(f, "*_p{i}")?,
            PlaceRoot::SretPtr => write!(f, "*_sret")?,
            PlaceRoot::ReturnSlot => write!(f, "_ret")?,
            PlaceRoot::Global(i) => write!(f, "_g{i}")?,
        }
        if self.offset_trits != 0 {
            write!(f, "+{}T", self.offset_trits)?;
        }
        write!(f, ":{}", self.ty.name())
    }
}

impl fmt::Display for MirProgram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, g) in self.globals.iter().enumerate() {
            writeln!(
                f,
                "global _g{i} ({}): {}",
                g.name,
                self.types.type_name(g.ty)
            )?;
        }
        for func in &self.funcs {
            writeln!(
                f,
                "func {} (sret={}, io={}T, locals={}T) -> {} {{",
                func.symbol,
                func.has_sret,
                func.io_size,
                func.locals_trits,
                self.types.type_name(func.return_type)
            )?;
            for bb in &func.blocks {
                writeln!(f, "  bb{}:", bb.id.0)?;
                for stmt in &bb.stmts {
                    writeln!(f, "    {stmt:?}")?;
                }
                writeln!(f, "    {:?}", bb.term)?;
            }
            writeln!(f, "}}")?;
        }
        Ok(())
    }
}
