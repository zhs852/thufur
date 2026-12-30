use crate::bytecode::Opcode;

pub(super) fn condition(value: &str, nonzero: bool) -> String {
    let relation = if nonzero { "!=" } else { "==" };
    format!("(as_type<uint4>({value}).x {relation} 0u)")
}

pub(super) fn expression(op: Opcode, a: [&str; 4]) -> Option<String> {
    use Opcode::*;
    if let Some(value) = sm5(op, a) {
        return Some(value);
    }
    if let Some(value) = super::wave::expression(op, a) {
        return Some(value);
    }
    let [x, y, z, _] = a;
    let cast =
        |value: &str, signed| format!("as_type<{}4>({value})", if signed { "int" } else { "uint" });
    let bits = |value: String| format!("as_type<float4>({value})");
    let u = |v: &str| cast(v, false);
    let i = |v: &str| cast(v, true);
    Some(match op {
        Div => format!("({x} / {y})"),
        Exp4 => format!("exp2({x})"),
        Log4 => format!("log2({x})"),
        Rsq4 => format!("(1.0 / sqrt({x}))"),
        Sqrt => format!("sqrt({x})"),
        Sin4 => format!("sin({x})"),
        Cos4 => format!("cos({x})"),
        Round => format!("rint({x})"),
        Floor => format!("floor({x})"),
        Ceil => format!("ceil({x})"),
        Trunc => format!("trunc({x})"),
        MovC => format!("select({z}, {y}, ({} != uint4(0u)))", u(x)),
        Eq | Ge | Lt | Ne | IEq | IGe | ILt | INe | ULt | UGe => {
            let symbol = match op {
                Eq | IEq => "==",
                Ne | INe => "!=",
                Ge | IGe | UGe => ">=",
                _ => "<",
            };
            let (left, right) = if matches!(op, IEq | IGe | ILt | INe) {
                (i(x), i(y))
            } else if matches!(op, ULt | UGe) {
                (u(x), u(y))
            } else {
                (x.into(), y.into())
            };
            bits(format!(
                "select(uint4(0u), uint4(0xffffffffu), ({left} {symbol} {right}))"
            ))
        }
        IAdd => bits(format!("({} + {})", u(x), u(y))),
        IMul => bits(format!("({} * {})", u(x), u(y))),
        IMulHi | UMulHi => bits(format!(
            "mulhi({}, {})",
            cast(x, op == IMulHi),
            cast(y, op == IMulHi)
        )),
        // Division by zero yields 0xffffffff for both quotient and remainder.
        UDiv | URem => bits(format!(
            "select({} {} {}, uint4(0xffffffffu), {} == uint4(0u))",
            u(x),
            if op == UDiv { "/" } else { "%" },
            u(y),
            u(y)
        )),
        IMad | UMad => bits(format!("({} * {} + {})", u(x), u(y), u(z))),
        INeg => bits(format!("(0u - {})", u(x))),
        IMax | IMin | UMax | UMin => {
            let signed = matches!(op, IMax | IMin);
            bits(format!(
                "{}({}, {})",
                if matches!(op, IMax | UMax) {
                    "max"
                } else {
                    "min"
                },
                cast(x, signed),
                cast(y, signed)
            ))
        }
        And | Or | Xor => bits(format!(
            "({} {} {})",
            u(x),
            match op {
                And => "&",
                Or => "|",
                _ => "^",
            },
            u(y)
        )),
        Not => bits(format!("(~{})", u(x))),
        Shl | UShr | IShr => bits(format!(
            "({} {} ({} & 31u))",
            cast(x, op == IShr),
            if op == Shl { "<<" } else { ">>" },
            u(y)
        )),
        IToF | UToF => format!("float4({})", cast(x, op == IToF)),
        FToI | FToU => {
            let (vector, scalar) = if op == FToI {
                ("int4", "thufur_dx_ftoi")
            } else {
                ("uint4", "thufur_dx_ftou")
            };
            bits(format!(
                "{vector}({scalar}({x}.x), {scalar}({x}.y), {scalar}({x}.z), {scalar}({x}.w))"
            ))
        }
        _ => return None,
    })
}

pub(super) fn helpers() -> &'static str {
    "int thufur_dx_ftoi(float x) {\nif (isnan(x)) return 0;\nif (x >= 2147483648.0) return 2147483647;\nif (x <= -2147483648.0) return (-2147483647 - 1);\nreturn int(x);\n}\nuint thufur_dx_ftou(float x) {\nif (isnan(x) || x <= 0.0) return 0u;\nif (x >= 4294967296.0) return 0xffffffffu;\nreturn uint(x);\n}\n"
}

fn sm5(op: Opcode, a: [&str; 4]) -> Option<String> {
    use Opcode::*;
    let [x, y, z, w] = a;
    let u = |v| format!("as_type<uint4>({v})");
    let bits = |v| format!("as_type<float4>({v})");
    Some(match op {
        Rcp4 => format!("(1.0f / {x})"),
        F32ToF16 => bits(format!("uint4(as_type<ushort4>(half4({x})))")),
        F16ToF32 => format!("float4(as_type<half4>(ushort4({})))", u(x)),
        ISub => bits(format!("({} - {})", u(x), u(y))),
        UAddCarry => bits(format!("uint4(({} + {}) < {})", u(x), u(y), u(x))),
        USubBorrow => bits(format!("uint4({} < {})", u(x), u(y))),
        CountBits => bits(format!("popcount({})", u(x))),
        Bfrev => bits(format!("reverse_bits({})", u(x))),
        FirstBitHi | FirstBitLo | FirstBitShi => {
            let value = if op == FirstBitShi {
                format!("({} ^ as_type<uint4>(as_type<int4>({x}) >> 31))", u(x))
            } else {
                u(x)
            };
            bits(format!(
                "select({}({value}), uint4(0xffffffffu), {value} == uint4(0u))",
                if op == FirstBitLo { "ctz" } else { "clz" }
            ))
        }
        Ubfe | Ibfe | Bfi => {
            let name = match op {
                Ubfe => "thufur_ubfe",
                Ibfe => "thufur_ibfe",
                _ => "thufur_bfi",
            };
            let lanes: Vec<_> = "xyzw"
                .chars()
                .map(|lane| {
                    let mut args = vec![
                        format!("{}.{}", u(x), lane),
                        format!("{}.{}", u(y), lane),
                        format!("{}.{}", u(z), lane),
                    ];
                    if op == Bfi {
                        args.push(format!("{}.{}", u(w), lane));
                    }
                    format!("{name}({})", args.join(", "))
                })
                .collect();
            bits(format!("uint4({})", lanes.join(", ")))
        }
        SwapInverse => format!("select({y}, {z}, {} != uint4(0u))", u(x)),
        _ => return None,
    })
}
