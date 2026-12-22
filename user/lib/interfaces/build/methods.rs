//! `methods.rs`: a module per interface with a constant per method, its
//! ordinal: `memory_account::ALLOCATE` for `MemoryAccount.allocate`. Calls
//! that are plain kernel messages use them as labels.

use crate::schema::Schemas;

pub fn generate(schemas: &Schemas) -> String {
    let mut code = String::new();
    for interface in &schemas.interfaces {
        code += &format!(
            "/// The methods of `{}`.\npub mod {} {{\n",
            interface.display_name, interface.name
        );
        for (ordinal, method) in interface.methods.iter().enumerate() {
            let name = method.name.to_uppercase();
            code += &format!("    pub const {name}: usize = {ordinal};\n");
        }
        code += "}\n";
    }
    code
}
