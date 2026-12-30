use super::*;

#[derive(Default)]
pub(crate) struct Linkage {
    pub interfaces: Vec<Interface>,
}

pub(crate) struct Interface {
    pub first: u32,
    pub count: u32,
    pub methods: u32,
    pub indexed: bool,
    pub tables: std::collections::BTreeSet<u32>,
}

impl Linkage {
    pub(crate) fn slots(&self) -> u32 {
        self.interfaces.last().map_or(0, |i| i.first + i.count)
    }

    pub(crate) fn valid(&self, instances: &[[u32; 2]]) -> bool {
        instances.len() == self.slots() as usize
            && self.interfaces.iter().all(|i| {
                instances[i.first as usize..(i.first + i.count) as usize]
                    .iter()
                    .all(|v| v[1] >> 27 == 0 && i.tables.contains(&v[0]))
            })
    }
}

impl Parser<'_> {
    pub(super) fn normalized_label(&mut self, kind: u32, id: u32) -> Result<Operand, Error> {
        let next = self.labels.len();
        let index = *self.labels.entry((kind, id)).or_insert(next);
        Ok(Operand::from(LABEL).with_index(index))
    }

    pub(super) fn linkage_declaration(&mut self, opcode: u32, token: u32) -> Result<(), Error> {
        if self.bindings.model != 0x50
            || token & 0x00fff800 & !(u32::from(opcode == 146) << 11) != 0
        {
            return Err(self.error(ErrorKind::Domain));
        }
        let id = self.read()?;
        if opcode == 144 {
            if self.labels.contains_key(&(17, id)) {
                return Err(self.error(ErrorKind::Domain));
            }
            self.normalized_label(17, id)?;
        } else if opcode == 145 {
            let count = self.read()? as usize;
            if self.function_tables.contains_key(&id) || count > self.end - self.at {
                return Err(self.error(ErrorKind::Domain));
            }
            let mut bodies = Vec::with_capacity(count);
            for _ in 0..count {
                let body = self.read()?;
                bodies.push(
                    *self
                        .labels
                        .get(&(17, body))
                        .ok_or(self.error(ErrorKind::Domain))?,
                );
            }
            self.function_tables.insert(id, bodies);
        } else {
            let methods = self.read()?;
            let sizes = self.read()?;
            let count = sizes >> 16;
            let choices = (sizes & 65535) as usize;
            if id != self.bindings.linkage.slots()
                || count == 0
                || count > 253 - id
                || choices == 0
                || choices > self.end - self.at
            {
                return Err(self.error(ErrorKind::Domain));
            }
            let mut tables = std::collections::BTreeSet::new();
            for _ in 0..choices {
                let table = self.read()?;
                if self
                    .function_tables
                    .get(&table)
                    .is_none_or(|b| b.len() != methods as usize)
                {
                    return Err(self.error(ErrorKind::Domain));
                }
                tables.insert(table);
            }
            self.bindings.linkage.interfaces.push(Interface {
                first: id,
                count,
                methods,
                indexed: token & (1 << 11) != 0,
                tables,
            });
        }
        Ok(())
    }

    pub(super) fn interface_call(&mut self, token: u32) -> Result<(), Error> {
        if self.bindings.model != 0x50 || token & 0x00fff800 != 0 {
            return Err(self.error(ErrorKind::Domain));
        }
        let method = self.read()?;
        let RawOperand {
            kind,
            indices,
            value: interface,
            ..
        } = self.raw_operand()?;
        let base = if interface.relative.is_some() {
            indices[0]
        } else {
            interface.index() as u32
        };
        let declaration = self
            .bindings
            .linkage
            .interfaces
            .iter()
            .find(|i| (i.first..i.first + i.count).contains(&base))
            .ok_or(self.error(ErrorKind::Domain))?;
        if kind != 19
            || method >= declaration.methods
            || interface.relative.is_some() && !declaration.indexed
        {
            return Err(self.error(ErrorKind::Domain));
        }
        let targets: Vec<_> = declaration
            .tables
            .iter()
            .map(|&table| (table, self.function_tables[&table][method as usize]))
            .collect();
        self.emit(instruction(Opcode::Switch, &[interface], self.at * 4))?;
        for (table, body) in targets {
            let mut case = instruction(Opcode::Case, &[], self.at * 4);
            case.operands[0].token = table;
            self.emit(case)?;
            let label = Operand::from(LABEL).with_index(body);
            self.emit(instruction(Opcode::Call, &[label], self.at * 4))?;
            self.emit(instruction(Opcode::Break, &[], self.at * 4))?;
        }
        self.emit(instruction(Opcode::EndSwitch, &[], self.at * 4))?;
        Ok(())
    }

    pub(super) fn validate_linkage(&self) -> Result<(), Error> {
        for (&(kind, _), &label) in &self.labels {
            if kind == 17
                && !self
                    .code
                    .iter()
                    .any(|i| i.op == Opcode::Label && i.operands[0].index() == label)
            {
                return Err(self.error(ErrorKind::Flow));
            }
        }
        for i in &self.code {
            for (index, a) in i.operands[..i.count].iter().enumerate() {
                if i.value_source(index)
                    && a.kind() == THIS
                    && a.index() >= self.bindings.linkage.slots() as usize
                {
                    return Err(self.error(ErrorKind::Domain));
                }
            }
        }
        Ok(())
    }
}
