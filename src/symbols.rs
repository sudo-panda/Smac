// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The names of code addresses, for the reports of Smac when a program
//! stops.
//!
//! A module of an ExeFS has a dynamic symbol table in its read-only segment
//! (`Nso::dynamic_symbols`). Each entry is an Elf64_Sym of 24 bytes: the
//! offset of the name in the string table (u32), the type and binding
//! (u8), the visibility (u8), the section index (u16), the value (u64) and
//! the size (u64), from the ELF-64 Object File Format specification. The
//! value of a symbol is an offset from the start of the module.

use crate::nso::Extent;

/// The size of an Elf64_Sym.
const SYMBOL_SIZE: usize = 24;

/// STT_FUNC: a symbol of a function, in the low 4 bits of the type and
/// binding byte.
const STT_FUNC: u8 = 2;

/// A function of a module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    /// The offset of the function from the start of the module.
    pub offset: u64,
    pub size: u64,
}

/// A module of a process: its name, where it is and its functions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Module {
    pub name: String,
    pub base: u64,
    pub size: u64,
    /// The functions of the module, by offset.
    pub symbols: Vec<Symbol>,
}

/// The modules of a process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Modules(pub Vec<Module>);

/// The functions that the dynamic symbol table `symbols` defines, with
/// their names from the string table `strings`, both in `ro`, the
/// read-only segment, by offset. A table that is not in `ro` gives no
/// functions.
pub fn function_symbols(ro: &[u8], strings: Extent, symbols: Extent) -> Vec<Symbol> {
    let table = |extent: Extent| {
        let start = extent.offset as usize;
        ro.get(start..start.checked_add(extent.size as usize)?)
    };
    let (Some(strings), Some(table)) = (table(strings), table(symbols)) else {
        return Vec::new();
    };
    let mut functions: Vec<Symbol> = table
        .as_chunks::<SYMBOL_SIZE>()
        .0
        .iter()
        .filter_map(|entry| {
            let name = u32::from_le_bytes(entry[0..4].try_into().unwrap()) as usize;
            let info = entry[4];
            let section = u16::from_le_bytes(entry[6..8].try_into().unwrap());
            let offset = u64::from_le_bytes(entry[8..16].try_into().unwrap());
            let size = u64::from_le_bytes(entry[16..24].try_into().unwrap());
            // A function that the module defines: not in section 0
            // (SHN_UNDEF).
            if info & 0xf != STT_FUNC || section == 0 {
                return None;
            }
            let name = strings.get(name..)?;
            let end = name
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(name.len());
            Some(Symbol {
                name: String::from_utf8_lossy(&name[..end]).into_owned(),
                offset,
                size,
            })
        })
        .collect();
    functions.sort_by_key(|symbol| symbol.offset);
    functions
}

impl Modules {
    /// `address` as "module+offset", with "(function+offset)" if a
    /// function of the module holds it (the one that starts last, if
    /// several do), or else "(after function+offset)" with the last
    /// function before it. An address outside the modules is a
    /// hexadecimal number.
    pub fn describe(&self, address: u64) -> String {
        let Some(module) = self
            .0
            .iter()
            .find(|module| (module.base..module.base + module.size).contains(&address))
        else {
            return format!("{address:#x}");
        };
        let offset = address - module.base;
        let place = format!("{}+{offset:#x}", module.name);
        let before: Vec<&Symbol> = module
            .symbols
            .iter()
            .take_while(|symbol| symbol.offset <= offset)
            .collect();
        let holder = before
            .iter()
            .rev()
            .find(|symbol| offset - symbol.offset < symbol.size);
        match (holder, before.last()) {
            (Some(symbol), _) => {
                format!("{place} ({}+{:#x})", symbol.name, offset - symbol.offset)
            }
            (None, Some(symbol)) => {
                format!(
                    "{place} (after {}+{:#x})",
                    symbol.name,
                    offset - symbol.offset
                )
            }
            (None, None) => place,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read-only segment with a string table at 0 and a symbol table at
    /// 0x40, with `symbols` as (name, info, section, offset, size).
    fn segment(symbols: &[(&str, u8, u16, u64, u64)]) -> (Vec<u8>, Extent, Extent) {
        let mut strings = vec![0];
        let mut table = Vec::new();
        for &(name, info, section, offset, size) in symbols {
            table.extend((strings.len() as u32).to_le_bytes());
            strings.extend(name.as_bytes());
            strings.push(0);
            table.extend([info, 0]);
            table.extend(section.to_le_bytes());
            table.extend(offset.to_le_bytes());
            table.extend(size.to_le_bytes());
        }
        assert!(strings.len() <= 0x40);
        let mut ro = strings.clone();
        ro.resize(0x40, 0);
        ro.extend(&table);
        let strings = Extent {
            offset: 0,
            size: strings.len() as u32,
        };
        let symbols = Extent {
            offset: 0x40,
            size: table.len() as u32,
        };
        (ro, strings, symbols)
    }

    #[test]
    fn the_functions_that_a_module_defines_by_offset() {
        // A global function (binding 1 << 4), an object (type 1), an
        // undefined function (section 0), and a local function.
        let (ro, strings, symbols) = segment(&[
            ("second", 0x12, 1, 0x200, 0x10),
            ("data", 0x11, 2, 0x100, 8),
            ("imported", 0x12, 0, 0, 0),
            ("first", 0x02, 1, 0x100, 0x20),
        ]);
        let functions = function_symbols(&ro, strings, symbols);
        let names: Vec<_> = functions
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect();
        assert_eq!(names, ["first", "second"]);
        assert_eq!((functions[1].offset, functions[1].size), (0x200, 0x10));
    }

    #[test]
    fn tables_outside_the_segment_give_no_functions() {
        let (ro, strings, mut symbols) = segment(&[("first", 0x12, 1, 0x100, 0x20)]);
        symbols.size = 0x1000;
        assert!(function_symbols(&ro, strings, symbols).is_empty());
    }

    #[test]
    fn an_address_gets_its_module_and_function() {
        let symbol = |name: &str, offset, size| Symbol {
            name: name.to_string(),
            offset,
            size,
        };
        let modules = Modules(vec![
            Module {
                name: "rtld".to_string(),
                base: 0x800_0000,
                size: 0x4000,
                symbols: vec![],
            },
            Module {
                name: "main".to_string(),
                base: 0x800_4000,
                size: 0x10000,
                symbols: vec![symbol("first", 0x100, 0x20), symbol("second", 0x200, 0x10)],
            },
        ]);
        assert_eq!(modules.describe(0x800_0010), "rtld+0x10");
        assert_eq!(modules.describe(0x800_4108), "main+0x108 (first+0x8)");
        assert_eq!(
            modules.describe(0x800_4180),
            "main+0x180 (after first+0x80)"
        );
        assert_eq!(modules.describe(0x800_4050), "main+0x50");
        assert_eq!(modules.describe(0x900_0000), "0x9000000");
    }

    /// A symbol of size 0 at the start of a function, after it in the
    /// table, does not hide the function.
    #[test]
    fn the_function_that_holds_an_address_wins_over_an_alias() {
        let modules = Modules(vec![Module {
            name: "main".to_string(),
            base: 0,
            size: 0x1000,
            symbols: vec![
                Symbol {
                    name: "a".to_string(),
                    offset: 0x100,
                    size: 0x20,
                },
                Symbol {
                    name: "alias".to_string(),
                    offset: 0x100,
                    size: 0,
                },
            ],
        }]);
        assert_eq!(modules.describe(0x108), "main+0x108 (a+0x8)");
        assert_eq!(modules.describe(0x180), "main+0x180 (after alias+0x80)");
    }
}
