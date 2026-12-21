//! Type canonicalization: resolving type constructors, expanding
//! aliases (local, foreign, and builtin), and union declarations.

use super::*;
use std::rc::Rc;

pub(super) fn canonicalize_union(env: &Env, union: &src::Union) -> CResult<can::Union> {
    let vars: Vec<Name> = union.vars.iter().map(|v| v.value.clone()).collect();
    let mut ctors = Vec::new();
    for (index, (name, args)) in union.ctors.iter().enumerate() {
        let args = args
            .iter()
            .map(|t| canonicalize_type(env, t))
            .collect::<CResult<Vec<_>>>()?;
        ctors.push(can::UnionCtor {
            name: name.value.clone(),
            index: index as u32,
            args,
            region: name.region,
        });
    }
    Ok(can::Union {
        name: union.name.value.clone(),
        vars,
        ctors,
    })
}

pub(super) fn canonicalize_type(env: &Env, tipe: &src::Type) -> CResult<can::Type> {
    canonicalize_type_help(env, tipe, &HashMap::new(), 0)
}

fn canonicalize_type_help(
    env: &Env,
    tipe: &src::Type,
    substitutions: &HashMap<Name, can::Type>,
    depth: u32,
) -> CResult<can::Type> {
    if depth > 100 {
        return Err(Error::new(
            "This type alias is recursive. Type aliases cannot refer to themselves; use a custom `type` instead.",
            tipe.region,
        ));
    }
    match &tipe.value {
        src::Type_::Lambda(arg, result) => Ok(can::Type::Lambda(
            Rc::new(canonicalize_type_help(env, arg, substitutions, depth)?),
            Rc::new(canonicalize_type_help(env, result, substitutions, depth)?),
        )),
        src::Type_::Var(name) => Ok(substitutions
            .get(name)
            .cloned()
            .unwrap_or_else(|| can::Type::Var(name.clone()))),
        src::Type_::Type(region, name, args) => {
            let args = args
                .iter()
                .map(|t| canonicalize_type_help(env, t, substitutions, depth))
                .collect::<CResult<Vec<_>>>()?;
            resolve_type(env, *region, None, name, args, depth)
        }
        src::Type_::TypeQual(region, qualifier, name, args) => {
            let args = args
                .iter()
                .map(|t| canonicalize_type_help(env, t, substitutions, depth))
                .collect::<CResult<Vec<_>>>()?;
            resolve_type(env, *region, Some(qualifier), name, args, depth)
        }
        src::Type_::Record(fields, ext) => {
            let fields = fields
                .iter()
                .map(|(name, t)| {
                    Ok((
                        name.value.clone(),
                        canonicalize_type_help(env, t, substitutions, depth)?,
                    ))
                })
                .collect::<CResult<Vec<_>>>()?;
            let ext_name = ext.as_ref().map(|e| e.value.clone());
            // If the extension variable is being substituted (e.g. an alias
            // `{ base | ... }` applied with a concrete record for `base`),
            // merge the substituted record's fields in, mirroring subst_can_type.
            match ext_name.as_ref().and_then(|e| substitutions.get(e)) {
                Some(can::Type::Record(more_fields, ext2)) => {
                    let mut merged = fields;
                    merged.extend(more_fields.iter().cloned());
                    Ok(can::Type::Record(Rc::new(merged), ext2.clone()))
                }
                Some(can::Type::Var(n)) => Ok(can::Type::Record(Rc::new(fields), Some(n.clone()))),
                _ => Ok(can::Type::Record(Rc::new(fields), ext_name)),
            }
        }
        src::Type_::Unit => Ok(can::Type::Unit),
        src::Type_::Tuple(a, b, rest) => {
            if rest.len() > 1 {
                return Err(Error::new(
                    "Tuples can only hold two or three values.",
                    tipe.region,
                ));
            }
            Ok(can::Type::Tuple(
                Rc::new(canonicalize_type_help(env, a, substitutions, depth)?),
                Rc::new(canonicalize_type_help(env, b, substitutions, depth)?),
                match rest.first() {
                    Some(t) => Some(Rc::new(canonicalize_type_help(env, t, substitutions, depth)?)),
                    None => None,
                },
            ))
        }
    }
}

fn resolve_type(
    env: &Env,
    region: Region,
    qualifier: Option<&Name>,
    name: &Name,
    args: Vec<can::Type>,
    depth: u32,
) -> CResult<can::Type> {
    match qualifier {
        None => {
            if env.local_types.contains(name) {
                return Ok(can::Type::Type(env.module_name.clone(), name.clone(), Rc::new(args)));
            }
            if let Some((vars, body)) = env.aliases.get(name) {
                // An alias that takes no arguments expands to the same type
                // every time, so it is expanded once and shared from then on
                // (see `subst_can_type` for why sharing matters).
                if vars.is_empty() && args.is_empty() {
                    if let Some(known) = env.expanded.borrow().get(name) {
                        return Ok(known.clone());
                    }
                    let expanded = expand_alias(env, region, name, vars, body, args, depth)?;
                    env.expanded.borrow_mut().insert(name.clone(), expanded.clone());
                    return Ok(expanded);
                }
                return expand_alias(env, region, name, vars, body, args, depth);
            }
            if let Some(module) = env.exposed_types.get(name) {
                return resolve_foreign_type(env, region, module, name, args);
            }
            if let Some(home) = builtins::lookup_type_home(name.as_str()) {
                return Ok(can::Type::Type(Name::from(home), name.clone(), Rc::new(args)));
            }
            Err(Error::new(
                format!("I cannot find a type named `{}`.", name),
                region,
            ))
        }
        Some(qualifier) => {
            let candidates = env.resolve_modules(qualifier);
            if candidates.is_empty() {
                return Err(Error::new(
                    format!("I cannot find a module named `{}`.", qualifier),
                    region,
                ));
            }
            let mut last_err = None;
            for module in &candidates {
                if *module == env.module_name {
                    match resolve_type(env, region, None, name, args.clone(), depth) {
                        Ok(t) => return Ok(t),
                        Err(e) => {
                            last_err = Some(e);
                            continue;
                        }
                    }
                }
                if builtins::lookup_type_home(name.as_str()) == Some(module.as_str()) {
                    return Ok(can::Type::Type(module.clone(), name.clone(), Rc::new(args)));
                }
                match resolve_foreign_type(env, region, module, name, args.clone()) {
                    Ok(t) => return Ok(t),
                    Err(e) => last_err = Some(e),
                }
            }
            Err(last_err.unwrap())
        }
    }
}

/// A type that lives in another user module: an exported union or alias.
fn resolve_foreign_type(
    env: &Env,
    region: Region,
    module: &Name,
    name: &Name,
    args: Vec<can::Type>,
) -> CResult<can::Type> {
    // Builtin aliases like Http.Metadata or Url.Url.
    if let Some((vars, body)) = builtins::lookup_alias(module.as_str(), name.as_str()) {
        if vars.len() != args.len() {
            return Err(arity_error(region, "type alias", name, vars.len(), args.len()));
        }
        return Ok(builtins::expand_signature_alias(vars, body, args));
    }
    // Builtin types addressed by module, e.g. `Http.Error` or `Html.Html`.
    if builtins::is_builtin_type(module.as_str(), name.as_str()) {
        return Ok(can::Type::Type(module.clone(), name.clone(), Rc::new(args)));
    }
    let interface = env.interfaces.get(module).ok_or_else(|| {
        Error::new(
            format!("The `{}` module does not have a type named `{}`.", module, name),
            region,
        )
    })?;
    if let Some(union) = interface.unions.get(name) {
        if union.vars.len() != args.len() {
            return Err(arity_error(region, "type", name, union.vars.len(), args.len()));
        }
        return Ok(can::Type::Type(module.clone(), name.clone(), Rc::new(args)));
    }
    if let Some((vars, body)) = interface.aliases.get(name) {
        if vars.len() != args.len() {
            return Err(arity_error(region, "type alias", name, vars.len(), args.len()));
        }
        let map: HashMap<Name, can::Type> = vars.iter().cloned().zip(args).collect();
        return Ok(subst_can_type(body, &map));
    }
    Err(Error::new(
        format!("The `{}` module does not have a type named `{}`.", module, name),
        region,
    ))
}

/// Substitute type variables in an already-canonical type (used to expand
/// aliases exported by other modules).
///
/// Whatever the substitution does not reach is *shared* with `tipe`, not
/// copied. An application's `Model` alias is a record of records hundreds of
/// nodes deep with not a variable in it, and every annotation that mentions it
/// got its own copy — which the type checker then walked to find out it had
/// seen it before, and the interface writer walked again. Shared, each of them
/// recognizes it by address.
pub(crate) fn subst_can_type(tipe: &can::Type, map: &HashMap<Name, can::Type>) -> can::Type {
    if map.is_empty() {
        return tipe.clone();
    }
    substituted(tipe, map).unwrap_or_else(|| tipe.clone())
}

/// `tipe` with `map` applied, or `None` if that changes nothing.
fn substituted(tipe: &can::Type, map: &HashMap<Name, can::Type>) -> Option<can::Type> {
    // `new` where the substitution reached, the original where it did not.
    fn shared(new: Option<can::Type>, old: &Rc<can::Type>) -> Rc<can::Type> {
        new.map_or_else(|| old.clone(), Rc::new)
    }
    match tipe {
        can::Type::Var(name) => map.get(name).cloned(),
        can::Type::Lambda(arg, result) => {
            let (new_arg, new_result) = (substituted(arg, map), substituted(result, map));
            if new_arg.is_none() && new_result.is_none() {
                return None;
            }
            Some(can::Type::Lambda(shared(new_arg, arg), shared(new_result, result)))
        }
        can::Type::Type(home, name, args) => {
            let new_args: Vec<Option<can::Type>> = args.iter().map(|a| substituted(a, map)).collect();
            if new_args.iter().all(Option::is_none) {
                return None;
            }
            Some(can::Type::Type(
                home.clone(),
                name.clone(),
                Rc::new(
                    new_args
                        .into_iter()
                        .zip(args.iter())
                        .map(|(new, old)| new.unwrap_or_else(|| old.clone()))
                        .collect(),
                ),
            ))
        }
        can::Type::Record(fields, ext) => {
            let changed: Vec<Option<can::Type>> =
                fields.iter().map(|(_, t)| substituted(t, map)).collect();
            let ext_becomes = ext.as_ref().and_then(|e| map.get(e));
            if ext_becomes.is_none() && changed.iter().all(Option::is_none) {
                return None;
            }
            let new_fields: Vec<(Name, can::Type)> = changed
                .into_iter()
                .zip(fields.iter())
                .map(|(new, (n, old))| (n.clone(), new.unwrap_or_else(|| old.clone())))
                .collect();
            Some(match ext_becomes {
                None => can::Type::Record(Rc::new(new_fields), ext.clone()),
                Some(can::Type::Var(n)) => can::Type::Record(Rc::new(new_fields), Some(n.clone())),
                Some(can::Type::Record(more_fields, ext2)) => {
                    let mut merged = new_fields;
                    merged.extend(more_fields.iter().cloned());
                    can::Type::Record(Rc::new(merged), ext2.clone())
                }
                Some(_) => can::Type::Record(Rc::new(new_fields), ext.clone()),
            })
        }
        can::Type::Unit => None,
        can::Type::Tuple(a, b, c) => {
            let (new_a, new_b) = (substituted(a, map), substituted(b, map));
            let new_c = c.as_ref().map(|c| (substituted(c, map), c));
            if new_a.is_none() && new_b.is_none() && new_c.as_ref().is_none_or(|(new, _)| new.is_none()) {
                return None;
            }
            Some(can::Type::Tuple(
                shared(new_a, a),
                shared(new_b, b),
                new_c.map(|(new, old)| shared(new, old)),
            ))
        }
    }
}

fn expand_alias(
    env: &Env,
    region: Region,
    name: &Name,
    vars: &[Name],
    body: &src::Type,
    args: Vec<can::Type>,
    depth: u32,
) -> CResult<can::Type> {
    if vars.len() != args.len() {
        return Err(arity_error(region, "type alias", name, vars.len(), args.len()));
    }
    let substitutions: HashMap<Name, can::Type> =
        vars.iter().cloned().zip(args).collect();
    canonicalize_type_help(env, body, &substitutions, depth + 1)
}
