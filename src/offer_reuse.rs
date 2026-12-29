//! Version-pinned [`zenanalyze_api::Offer`] reuse shared by `auto_tune`,
//! `palette_gate`, and `content_branching`.

/// Reuse `names` from a shared [`zenanalyze_api::Offer`], **version-pinned to
/// this build's feature code versions**.
///
/// The contract keys reuse on each feature's qualified `name@hex8`, where the
/// hex is that feature's *code* version. Building the wanted identities from
/// THIS build's `feature_version_hash_by_name` means an offer produced by a
/// `zenanalyze` whose definition of any wanted feature has drifted misses,
/// falling back cleanly to a local extraction pass.
pub(crate) fn reuse_pinned(offer: &zenanalyze_api::Offer<'_>, names: &[&str]) -> Option<Vec<f32>> {
    let qualified: Vec<String> = names
        .iter()
        .map(|n| {
            let full = zenanalyze::versioning::feature_version_hash_by_name(n)?;
            Some(zenanalyze_api::NamedFeature::qualified_for(
                n,
                zenanalyze_api::NamedFeature::fold_hash(full),
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    let wants: Vec<zenanalyze_api::NamedFeature<'_>> = qualified
        .iter()
        .map(|q| zenanalyze_api::NamedFeature::from_qualified(q))
        .collect();
    offer.reuse_for(&zenanalyze_api::Request::new(
        zenanalyze_api::Select::Features(&wants),
    ))
}
