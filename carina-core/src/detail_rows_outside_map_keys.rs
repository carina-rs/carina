use super::*;
use crate::diff_helpers::map_entry_is_map;

#[derive(Debug)]
enum OutsideEntry {
    Removed(Value),
    Nested(BTreeMap<String, OutsideEntry>),
}

fn outside_keys(
    observed: &Value,
    projected: Option<&Value>,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
) -> BTreeMap<String, OutsideEntry> {
    let Value::Concrete(ConcreteValue::Map(observed)) = observed else {
        return BTreeMap::new();
    };
    let projected = value_map(projected);
    let is_map = map_entry_is_map(attr_type, defs);
    let mut outside = BTreeMap::new();
    for (key, value) in observed {
        let projected = projected.and_then(|map| map.get(key));
        let child_type = map_entry_subtype(attr_type, key, defs);
        if child_type.is_none() || (!is_map && projected.is_none()) {
            continue;
        }
        if is_map && projected.is_none() {
            outside.insert(key.clone(), OutsideEntry::Removed(value.clone()));
        } else {
            let nested = outside_keys(value, projected, child_type, defs);
            if !nested.is_empty() {
                outside.insert(key.clone(), OutsideEntry::Nested(nested));
            }
        }
    }
    outside
}

fn value_map(value: Option<&Value>) -> Option<&IndexMap<String, Value>> {
    match value {
        Some(Value::Concrete(ConcreteValue::Map(map))) => Some(map),
        _ => None,
    }
}

fn entry_key(entry: &MapDiffEntryIR) -> &str {
    match entry {
        MapDiffEntryIR::Added { key, .. }
        | MapDiffEntryIR::Removed { key, .. }
        | MapDiffEntryIR::Changed { key, .. }
        | MapDiffEntryIR::NestedMapDiff { key, .. }
        | MapDiffEntryIR::NestedListOfMapsDiff { key, .. }
        | MapDiffEntryIR::StringListChanged { key, .. } => key.raw(),
    }
}

fn removed_entries(value: Option<&Value>) -> Vec<MapDiffEntryIR> {
    value_map(value)
        .into_iter()
        .flatten()
        .map(|(key, value)| MapDiffEntryIR::Removed {
            key: RenderedKey::from_raw(key),
            value: render_value(value),
            annotation: None,
        })
        .collect()
}

fn merge_entries(
    mut entries: Vec<MapDiffEntryIR>,
    outside: BTreeMap<String, OutsideEntry>,
    projected: Option<&Value>,
) -> NonEmptyVec<MapDiffEntryIR> {
    for (key, outside) in outside {
        let entry = match outside {
            OutsideEntry::Removed(value) => MapDiffEntryIR::Removed {
                key: RenderedKey::from_raw(&key),
                value: render_value(&value),
                annotation: Some("# not managed by Carina".into()),
            },
            OutsideEntry::Nested(outside) => {
                let projected = value_map(projected).and_then(|map| map.get(&key));
                let base = match entries.iter().position(|entry| entry_key(entry) == key) {
                    Some(index)
                        if matches!(entries[index], MapDiffEntryIR::NestedMapDiff { .. }) =>
                    {
                        let MapDiffEntryIR::NestedMapDiff {
                            entries: nested, ..
                        } = entries.remove(index)
                        else {
                            unreachable!("nested map entry")
                        };
                        nested.into_vec()
                    }
                    Some(index) if matches!(entries[index], MapDiffEntryIR::Removed { .. }) => {
                        entries.remove(index);
                        removed_entries(projected)
                    }
                    _ => Vec::new(),
                };
                MapDiffEntryIR::NestedMapDiff {
                    key: RenderedKey::from_raw(&key),
                    entries: merge_entries(base, outside, projected),
                }
            }
        };
        entries.push(entry);
    }
    entries.sort_by(|a, b| entry_key(a).cmp(entry_key(b)));
    NonEmptyVec::from_vec(entries).expect("outside keys are non-empty")
}

fn row_key(row: &DetailRow) -> Option<&str> {
    match row {
        DetailRow::Changed { key, .. }
        | DetailRow::MapDiff { key, .. }
        | DetailRow::Removed { key, .. }
        | DetailRow::StringListDiff { key, .. }
        | DetailRow::ListOfMapsDiff { key, .. } => Some(key),
        _ => None,
    }
}

// All values here come from the protected historical display projection.
pub(super) fn add_update_rows(
    rows: &mut Vec<DetailRow>,
    observed: &CanonicalComparisonAttributes,
    projected: &CanonicalComparisonAttributes,
    desired: &CanonicalComparisonAttributes,
    patch_members: &[crate::provider::UpdatePatchMember],
    schema: Option<&ResourceSchema>,
) -> usize {
    let Some(schema) = schema else {
        return 0;
    };
    let mut now_visible = 0;
    for member in patch_members {
        let key = &member.key;
        let Some(value) = observed.get(key) else {
            continue;
        };
        let outside = outside_keys(
            value,
            projected.get(key),
            schema.attributes.get(key).map(|attr| &attr.attr_type),
            &schema.defs,
        );
        if outside.is_empty() {
            continue;
        }
        let index = rows
            .iter()
            .position(|row| row_key(row) == Some(key.as_str()));
        let base = match index {
            Some(index) if matches!(rows[index], DetailRow::MapDiff { .. }) => {
                let DetailRow::MapDiff { entries, .. } = rows.remove(index) else {
                    unreachable!("map row")
                };
                entries.into_vec()
            }
            Some(index) if matches!(rows[index], DetailRow::Removed { .. }) => {
                rows.remove(index);
                removed_entries(projected.get(key))
            }
            None => {
                now_visible += usize::from(
                    desired.contains_key(key)
                        && (projected.contains_key(key) || schema.write_only_bearing(key)),
                );
                Vec::new()
            }
            _ => Vec::new(),
        };
        let row = DetailRow::MapDiff {
            key: key.clone(),
            entries: merge_entries(base, outside, projected.get(key)),
        };
        let index = index.unwrap_or_else(|| {
            rows.iter()
                .position(|row| row_key(row).is_some_and(|other| other > key.as_str()))
                .unwrap_or(rows.len())
        });
        rows.insert(index, row);
    }
    now_visible
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explicit::{ExplicitFieldsView, build_from_value};
    use crate::resource::{
        ParsedIgnorePath, ParsedIgnorePathSegment, Resource, Value as InputValue,
    };
    use crate::schema::{
        PatternAttributeSchema, PatternAttributeType as AT, PatternResourceSchema,
        PatternStructField as Field,
    };

    fn text(value: &str) -> InputValue {
        InputValue::Concrete(ConcreteValue::String(value.into()))
    }

    fn map(entries: Vec<(&str, InputValue)>) -> InputValue {
        InputValue::Concrete(ConcreteValue::Map(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        ))
    }

    fn compute(
        ty: AT,
        authored: InputValue,
        observed: InputValue,
        desired: Option<InputValue>,
        ignore: Vec<ParsedIgnorePath>,
    ) -> BTreeMap<String, OutsideEntry> {
        let schema = PatternResourceSchema::new("test.Item")
            .attribute(PatternAttributeSchema::optional("payload", ty).build())
            .validate()
            .unwrap();
        let mut resource: Resource = Resource::new("test.Item", "e")
            .with_attribute("payload", desired.as_ref().unwrap_or(&observed).clone());
        resource.directives.ignore_changes = ignore;
        let ignored = crate::resource::resolve_ignore_changes(&resource, &schema).unwrap();
        let schema = schema.as_schema();
        let record =
            ExplicitFieldsView::from_desired(build_from_value(&map(vec![("payload", authored)])));
        let observed = CanonicalComparisonAttributes::canonicalize(
            BTreeMap::from([("payload".into(), observed.to_snapshot())]),
            schema,
        );
        let desired = CanonicalComparisonAttributes::canonicalize(
            desired
                .into_iter()
                .map(|value| ("payload".into(), value.to_snapshot()))
                .collect::<BTreeMap<_, _>>(),
            schema,
        );
        let masked = ignored.mask_comparison_attributes(&desired, &observed, None, Some(schema));
        let projected = project_from_attrs(
            &masked,
            Some(&record),
            Some(schema),
            crate::differ::exact_comparison_context_for_tests(),
        );
        outside_keys(
            masked.current().get("payload").unwrap(),
            projected.attributes().get("payload"),
            Some(&schema.attributes["payload"].attr_type),
            &schema.defs,
        )
    }

    #[test]
    fn map_keys_are_outside_but_struct_fields_are_not() {
        let authored = map(vec![("a", text("1"))]);
        let observed = map(vec![("a", text("1")), ("outside", text("1"))]);
        let desired = Some(map(vec![("a", text("2"))]));
        let outside = compute(
            AT::map(AT::string()),
            authored.clone(),
            observed.clone(),
            desired.clone(),
            vec![],
        );
        assert_eq!(
            outside.keys().map(String::as_str).collect::<Vec<_>>(),
            ["outside"]
        );
        let outside = compute(
            AT::struct_(
                "Fields",
                vec![
                    Field::optional("a", AT::string()).build(),
                    Field::optional("outside", AT::string()).build(),
                ],
            ),
            authored,
            observed,
            desired,
            vec![],
        );
        assert!(outside.is_empty(), "{outside:?}");
    }

    #[test]
    fn unauthored_struct_field_that_is_a_map_stays_hidden() {
        let outside = compute(
            AT::struct_(
                "Config",
                vec![
                    Field::optional("label", AT::string()).build(),
                    Field::optional("labels", AT::map(AT::string())).build(),
                ],
            ),
            map(vec![("label", text("1"))]),
            map(vec![
                ("label", text("1")),
                ("labels", map(vec![("outside", text("1"))])),
            ]),
            Some(map(vec![("label", text("2"))])),
            vec![],
        );
        assert!(outside.is_empty(), "{outside:?}");
    }

    #[test]
    fn maps_reached_through_structs_and_maps_are_walked() {
        let config = |extra| {
            let mut labels = vec![("a", text("1"))];
            if extra {
                labels.push(("outside", text("1")));
            }
            map(vec![("entry", map(vec![("labels", map(labels))]))])
        };
        let outside = compute(
            AT::map(AT::struct_(
                "Config",
                vec![Field::optional("labels", AT::map(AT::string())).build()],
            )),
            config(false),
            config(true),
            Some(config(false)),
            vec![],
        );
        let OutsideEntry::Nested(entry) = &outside["entry"] else {
            panic!("{outside:?}")
        };
        let OutsideEntry::Nested(labels) = &entry["labels"] else {
            panic!("{entry:?}")
        };
        assert!(matches!(&labels["outside"], OutsideEntry::Removed(_)));
    }

    #[test]
    fn maps_inside_list_elements_are_not_walked() {
        let authored = InputValue::Concrete(ConcreteValue::List(vec![map(vec![("a", text("1"))])]));
        let observed = InputValue::Concrete(ConcreteValue::List(vec![map(vec![
            ("a", text("1")),
            ("outside", text("1")),
        ])]));
        let outside = compute(
            AT::list(AT::map(AT::string())),
            authored.clone(),
            observed,
            Some(authored),
            vec![],
        );
        assert!(outside.is_empty(), "{outside:?}");
    }

    #[test]
    fn ignored_map_key_is_not_an_outside_removal() {
        let authored = map(vec![("k", text("1")), ("a", text("1"))]);
        let outside = compute(
            AT::map(AT::string()),
            authored,
            map(vec![
                ("k", text("external")),
                ("a", text("1")),
                ("outside", text("1")),
            ]),
            Some(map(vec![("k", text("1")), ("a", text("2"))])),
            vec![ParsedIgnorePath::new(
                [
                    ParsedIgnorePathSegment::Attribute("payload".into()),
                    ParsedIgnorePathSegment::MapKey("k".into()),
                ]
                .into(),
            )],
        );
        assert_eq!(
            outside.keys().map(String::as_str).collect::<Vec<_>>(),
            ["outside"]
        );
    }

    #[test]
    fn desired_widening_keeps_a_newly_authored_key_managed() {
        let outside = compute(
            AT::map(AT::string()),
            map(vec![("a", text("1"))]),
            map(vec![
                ("a", text("1")),
                ("new", text("1")),
                ("outside", text("1")),
            ]),
            Some(map(vec![("a", text("1")), ("new", text("2"))])),
            vec![],
        );
        assert_eq!(
            outside.keys().map(String::as_str).collect::<Vec<_>>(),
            ["outside"]
        );
    }

    #[test]
    fn outside_removals_merge_in_key_order() {
        let outside = BTreeMap::from([(
            "outside".into(),
            OutsideEntry::Removed(text("1").to_snapshot()),
        )]);
        let entries = merge_entries(
            vec![
                MapDiffEntryIR::Added {
                    key: RenderedKey::from_raw("z"),
                    value: render_string_text("2"),
                    annotation: None,
                },
                MapDiffEntryIR::Changed {
                    key: RenderedKey::from_raw("a"),
                    old: render_string_text("1"),
                    new: render_string_text("2"),
                    annotation: None,
                },
            ],
            outside,
            None,
        );
        assert_eq!(
            entries.iter().map(entry_key).collect::<Vec<_>>(),
            ["a", "outside", "z"]
        );
        assert!(
            matches!(&entries.as_slice()[1], MapDiffEntryIR::Removed { annotation: Some(note), .. } if note == "# not managed by Carina")
        );
    }

    #[test]
    fn removing_a_struct_expands_nested_map_removals() {
        let projected = map(vec![("labels", map(vec![("a", text("1"))]))]).to_snapshot();
        let outside = BTreeMap::from([(
            "labels".into(),
            OutsideEntry::Nested(BTreeMap::from([(
                "outside".into(),
                OutsideEntry::Removed(text("1").to_snapshot()),
            )])),
        )]);
        let entries = merge_entries(removed_entries(Some(&projected)), outside, Some(&projected));
        let MapDiffEntryIR::NestedMapDiff { entries, .. } = &entries.as_slice()[0] else {
            panic!("{entries:?}")
        };
        assert_eq!(
            entries.iter().map(entry_key).collect::<Vec<_>>(),
            ["a", "outside"]
        );
        assert!(matches!(
            &entries.as_slice()[0],
            MapDiffEntryIR::Removed {
                annotation: None,
                ..
            }
        ));
    }

    #[test]
    fn protected_outside_values_remain_secret() {
        let outside = BTreeMap::from([(
            "outside".into(),
            OutsideEntry::Removed(text("SEKRET").into_secret().to_snapshot()),
        )]);
        let entries = merge_entries(vec![], outside, None);
        let MapDiffEntryIR::Removed { value, .. } = &entries.as_slice()[0] else {
            panic!("{entries:?}")
        };
        assert_eq!(value.plain(), "(secret)");
    }
}
