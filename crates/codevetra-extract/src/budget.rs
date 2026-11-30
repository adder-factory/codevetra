use std::mem::size_of;

mod arithmetic;
pub use arithmetic::{native_extraction_reservation, native_output_limit, native_read_reservation};

use codevetra_domain::SourceSpan;

use crate::{
    Containment, ExtractError, ExtractedCallScopeSite, ExtractedFile, ExtractedImportBinding,
    ExtractedNumericalSite, ExtractedReceiverBinding, ExtractedReceiverEvidence,
    ExtractedReceiverLookup, ExtractedReference, ExtractedSymbol, ExtractionDiagnostic,
    JavascriptMemberCallContext, JavascriptMemberReceiver, SourceSnapshot,
};

// The transient construction budget charges two vector-growth slots per fact so an allocation
// cannot outrun supervisor accounting. It is deliberately separate from the smaller retained
// output ceiling checked against the completed file.
// Dense schemas can emit several bounded graph facts per source token. The completed output stays
// below the independent 64x construction reservation while admitting generated API fixtures.
const MINIMUM_FACT_LIMIT: u64 = 1024;
const MINIMUM_STRING_LIMIT_BYTES: u64 = 4096;
const MAXIMUM_FACT_STRING_BYTES: u64 = 256 * 1024;
const MAXIMUM_QUALIFIER_SEPARATOR_BYTES: u64 = 512;
const VECTOR_GROWTH_ALLOWANCE: u64 = 2;

pub(crate) struct ExtractionBudget {
    retained_output_limit: u64,
    working_limit: u64,
    string_limit: u64,
    fact_limit: u64,
    retained_bytes: u64,
    facts: u64,
}

impl ExtractionBudget {
    pub(crate) fn new(snapshot: &SourceSnapshot) -> Result<Self, ExtractError> {
        let source_bytes = snapshot.byte_size();
        let retained_output_limit =
            native_output_limit(source_bytes).ok_or(ExtractError::OutputLimit)?;
        let working_limit =
            native_extraction_reservation(source_bytes).ok_or(ExtractError::OutputLimit)?;
        let string_limit = source_bytes
            .checked_add(MAXIMUM_QUALIFIER_SEPARATOR_BYTES)
            .ok_or(ExtractError::OutputLimit)?
            .clamp(MINIMUM_STRING_LIMIT_BYTES, MAXIMUM_FACT_STRING_BYTES);
        let fact_limit = source_bytes
            .checked_add(MINIMUM_FACT_LIMIT)
            .ok_or(ExtractError::OutputLimit)?;
        let retained_bytes = snapshot_header_bytes(snapshot).ok_or(ExtractError::OutputLimit)?;
        if retained_bytes > retained_output_limit || retained_bytes > working_limit {
            return Err(ExtractError::OutputLimit);
        }
        Ok(Self {
            retained_output_limit,
            working_limit,
            string_limit,
            fact_limit,
            retained_bytes,
            facts: 0,
        })
    }

    pub(crate) fn reserve_fact<'value>(
        &mut self,
        retained_bytes: u64,
        strings: impl IntoIterator<Item = &'value str>,
    ) -> Result<(), ExtractError> {
        if strings
            .into_iter()
            .any(|value| usize_to_u64(value.len()) > self.string_limit)
        {
            return Err(ExtractError::OutputLimit);
        }
        let facts = self.facts.checked_add(1).ok_or(ExtractError::OutputLimit)?;
        let next = self
            .retained_bytes
            .checked_add(retained_bytes)
            .ok_or(ExtractError::OutputLimit)?;
        if facts > self.fact_limit || next > self.working_limit {
            return Err(ExtractError::OutputLimit);
        }
        self.facts = facts;
        self.retained_bytes = next;
        Ok(())
    }

    pub(crate) const fn output_limit(&self) -> u64 {
        self.retained_output_limit
    }

    pub(crate) fn ensure_string_length(&self, length: usize) -> Result<(), ExtractError> {
        let length = usize_to_u64(length);
        if length > self.string_limit || length > MAXIMUM_FACT_STRING_BYTES {
            Err(ExtractError::OutputLimit)
        } else {
            Ok(())
        }
    }

    /// Charge working memory a walker retains beyond the emitted facts.
    pub(crate) fn reserve_working_bytes(&mut self, bytes: u64) -> Result<(), ExtractError> {
        self.retained_bytes = self
            .retained_bytes
            .checked_add(bytes)
            .filter(|next| *next <= self.working_limit)
            .ok_or(ExtractError::OutputLimit)?;
        Ok(())
    }

    pub(crate) fn reserve_additional_string(&mut self, value: &str) -> Result<(), ExtractError> {
        self.ensure_string_length(value.len())?;
        self.retained_bytes = self
            .retained_bytes
            .checked_add(usize_to_u64(value.len()))
            .filter(|next| *next <= self.working_limit)
            .ok_or(ExtractError::OutputLimit)?;
        Ok(())
    }
}

pub(crate) fn ensure_fact_string_length(length: usize) -> Result<(), ExtractError> {
    if usize_to_u64(length) > MAXIMUM_FACT_STRING_BYTES {
        Err(ExtractError::OutputLimit)
    } else {
        Ok(())
    }
}

impl ExtractedFile {
    /// Modeled Rust-owned bytes retained by this output, including vector/string capacity.
    #[must_use]
    pub fn modeled_retained_bytes(&self) -> u64 {
        file_header_bytes(self)
            .and_then(|base| {
                base.checked_add(vector_bytes::<ExtractedSymbol>(self.symbols.capacity()))
            })
            .and_then(|bytes| {
                self.symbols.iter().try_fold(bytes, |total, symbol| {
                    total.checked_add(symbol_heap_bytes(symbol))
                })
            })
            .and_then(|bytes| {
                bytes.checked_add(vector_bytes::<Containment>(self.containments.capacity()))
            })
            .and_then(|bytes| {
                self.containments.iter().try_fold(bytes, |total, edge| {
                    total.checked_add(containment_string_bytes(edge))
                })
            })
            .and_then(|bytes| {
                bytes.checked_add(vector_bytes::<ExtractedReference>(
                    self.references.capacity(),
                ))
            })
            .and_then(|bytes| {
                self.references.iter().try_fold(bytes, |total, reference| {
                    total.checked_add(reference_string_bytes(reference))
                })
            })
            .and_then(|bytes| {
                bytes.checked_add(vector_bytes::<ExtractedCallScopeSite>(
                    self.call_scope_sites.capacity(),
                ))
            })
            .and_then(|bytes| {
                self.call_scope_sites.iter().try_fold(bytes, |total, site| {
                    total.checked_add(usize_to_u64(site.owner.as_str().len()))
                })
            })
            .and_then(|bytes| {
                bytes.checked_add(vector_bytes::<JavascriptMemberCallContext>(
                    self.javascript_member_calls.capacity(),
                ))
            })
            .and_then(|bytes| {
                self.javascript_member_calls
                    .iter()
                    .try_fold(bytes, |total, call| {
                        total.checked_add(javascript_call_context_string_bytes(call))
                    })
            })
            .and_then(|bytes| {
                bytes.checked_add(vector_bytes::<SourceSpan>(
                    self.resolution_abstentions.capacity(),
                ))
            })
            .and_then(|bytes| {
                bytes.checked_add(vector_bytes::<(SourceSpan, SourceSpan)>(
                    self.local_type_scopes.capacity(),
                ))
            })
            .and_then(|bytes| {
                bytes.checked_add(
                    self.receiver_evidence
                        .as_deref()
                        .map_or(0, receiver_evidence_bytes),
                )
            })
            .and_then(|bytes| {
                bytes.checked_add(vector_bytes::<ExtractedNumericalSite>(
                    self.numerical_sites.capacity(),
                ))
            })
            .and_then(|bytes| {
                self.numerical_sites.iter().try_fold(bytes, |total, site| {
                    total.checked_add(numerical_site_string_bytes(site))
                })
            })
            .and_then(|bytes| {
                bytes.checked_add(vector_bytes::<ExtractedImportBinding>(
                    self.import_bindings.capacity(),
                ))
            })
            .and_then(|bytes| {
                self.import_bindings
                    .iter()
                    .try_fold(bytes, |total, binding| {
                        total.checked_add(import_binding_string_bytes(binding))
                    })
            })
            .and_then(|bytes| {
                bytes.checked_add(vector_bytes::<ExtractionDiagnostic>(
                    self.diagnostics.capacity(),
                ))
            })
            .and_then(|bytes| bytes.checked_add(usize_to_u64(self.test_search_text.capacity())))
            .unwrap_or(u64::MAX)
    }

    /// Whether this output fits the per-file retained-output `limit`.
    ///
    /// Facts are pushed with amortized doubling, so a completed fact vector can carry nearly
    /// one unused slot per retained element. The transient construction budget already charges
    /// that growth; the retained-output ceiling bounds the facts the completed file keeps. An
    /// output over the limit therefore returns its unused capacity to the allocator and is
    /// measured again, so the verdict no longer depends on where a fact count falls between
    /// two powers of two. An output within the limit is left untouched.
    pub(crate) fn fits_retained_output(&mut self, limit: u64) -> bool {
        if self.modeled_retained_bytes() <= limit {
            return true;
        }
        self.release_unused_capacity();
        self.modeled_retained_bytes() <= limit
    }

    fn release_unused_capacity(&mut self) {
        self.symbols.shrink_to_fit();
        self.containments.shrink_to_fit();
        self.references.shrink_to_fit();
        self.call_scope_sites.shrink_to_fit();
        self.javascript_member_calls.shrink_to_fit();
        self.resolution_abstentions.shrink_to_fit();
        self.local_type_scopes.shrink_to_fit();
        if let Some(evidence) = self.receiver_evidence.as_deref_mut() {
            evidence.lookups.shrink_to_fit();
            evidence.bindings.shrink_to_fit();
        }
        self.numerical_sites.shrink_to_fit();
        self.import_bindings.shrink_to_fit();
        self.diagnostics.shrink_to_fit();
        self.test_search_text.shrink_to_fit();
    }
}

fn receiver_evidence_bytes(evidence: &ExtractedReceiverEvidence) -> u64 {
    let header = usize_to_u64(size_of::<ExtractedReceiverEvidence>())
        .checked_add(vector_bytes::<ExtractedReceiverLookup>(
            evidence.lookups.capacity(),
        ))
        .and_then(|bytes| {
            bytes.checked_add(vector_bytes::<ExtractedReceiverBinding>(
                evidence.bindings.capacity(),
            ))
        });
    header
        .and_then(|bytes| {
            evidence.lookups.iter().try_fold(bytes, |total, lookup| {
                total.checked_add(usize_to_u64(lookup.lookup.capacity()))
            })
        })
        .and_then(|bytes| {
            evidence.bindings.iter().try_fold(bytes, |total, binding| {
                total
                    .checked_add(
                        binding
                            .class_id
                            .as_ref()
                            .map_or(0, |id| usize_to_u64(id.as_str().len())),
                    )?
                    .checked_add(
                        binding
                            .name
                            .as_ref()
                            .map_or(0, |name| usize_to_u64(name.capacity())),
                    )
            })
        })
        .unwrap_or(u64::MAX)
}

pub(crate) fn symbol_budget_bytes(symbol: &ExtractedSymbol) -> u64 {
    vector_growth_bytes::<ExtractedSymbol>().saturating_add(symbol_heap_bytes(symbol))
}

pub(crate) fn containment_budget_bytes(edge: &Containment) -> u64 {
    vector_growth_bytes::<Containment>().saturating_add(containment_string_bytes(edge))
}

pub(crate) fn reference_budget_bytes(reference: &ExtractedReference) -> u64 {
    vector_growth_bytes::<ExtractedReference>().saturating_add(reference_string_bytes(reference))
}

pub(crate) fn call_scope_site_budget_bytes(site: &ExtractedCallScopeSite) -> u64 {
    vector_growth_bytes::<ExtractedCallScopeSite>()
        .saturating_add(usize_to_u64(site.owner.as_str().len()))
}

pub(crate) fn javascript_call_context_budget_bytes(call: &JavascriptMemberCallContext) -> u64 {
    vector_growth_bytes::<JavascriptMemberCallContext>()
        .saturating_add(javascript_call_context_string_bytes(call))
}

fn javascript_call_context_string_bytes(call: &JavascriptMemberCallContext) -> u64 {
    match &call.receiver {
        JavascriptMemberReceiver::Constructor(name)
        | JavascriptMemberReceiver::UnprovenConstructor(name) => usize_to_u64(name.capacity()),
        JavascriptMemberReceiver::Shadowed
        | JavascriptMemberReceiver::Uncertain
        | JavascriptMemberReceiver::LocalImport => 0,
    }
}

pub(crate) fn numerical_site_budget_bytes(site: &ExtractedNumericalSite) -> u64 {
    vector_growth_bytes::<ExtractedNumericalSite>()
        .saturating_add(numerical_site_string_bytes(site))
}

pub(crate) fn import_binding_budget_bytes(binding: &ExtractedImportBinding) -> u64 {
    vector_growth_bytes::<ExtractedImportBinding>()
        .saturating_add(import_binding_string_bytes(binding))
}

pub(crate) fn diagnostic_budget_bytes() -> u64 {
    vector_growth_bytes::<ExtractionDiagnostic>()
}

fn file_header_bytes(file: &ExtractedFile) -> Option<u64> {
    usize_to_u64(size_of::<ExtractedFile>())
        .checked_add(usize_to_u64(file.file_id.as_str().len()))
        .and_then(|bytes| bytes.checked_add(usize_to_u64(file.path.as_str().len())))
        .and_then(|bytes| bytes.checked_add(usize_to_u64(file.content_hash.as_str().len())))
}

fn snapshot_header_bytes(snapshot: &SourceSnapshot) -> Option<u64> {
    usize_to_u64(size_of::<ExtractedFile>())
        .checked_add(usize_to_u64(snapshot.file_id().as_str().len()))
        .and_then(|bytes| bytes.checked_add(usize_to_u64(snapshot.path().as_str().len())))
        .and_then(|bytes| bytes.checked_add(usize_to_u64(snapshot.content_hash().as_str().len())))
}

fn symbol_heap_bytes(symbol: &ExtractedSymbol) -> u64 {
    usize_to_u64(symbol.id.as_str().len())
        .checked_add(usize_to_u64(symbol.name.capacity()))
        .and_then(|bytes| bytes.checked_add(usize_to_u64(symbol.qualified_name.capacity())))
        .and_then(|bytes| {
            bytes.checked_add(usize_to_u64(
                symbol.signature.as_ref().map_or(0, String::capacity),
            ))
        })
        .and_then(|bytes| {
            bytes.checked_add(usize_to_u64(
                symbol.docstring.as_ref().map_or(0, String::capacity),
            ))
        })
        .and_then(|bytes| bytes.checked_add(usize_to_u64(symbol.health.retained_bytes())))
        .and_then(|bytes| bytes.checked_add(usize_to_u64(symbol.body_search_text.capacity())))
        .and_then(|bytes| bytes.checked_add(usize_to_u64(symbol.structural_digest.as_str().len())))
        .and_then(|bytes| bytes.checked_add(usize_to_u64(symbol.clone_shape_digest.as_str().len())))
        .and_then(|bytes| {
            bytes.checked_add(usize_to_u64(symbol.clone_token_profile.as_ref().map_or(
                0,
                |profile| {
                    size_of::<crate::CloneTokenProfile>().saturating_add(profile.retained_bytes())
                },
            )))
        })
        .unwrap_or(u64::MAX)
}

fn containment_string_bytes(edge: &Containment) -> u64 {
    usize_to_u64(edge.parent.as_str().len()).saturating_add(usize_to_u64(edge.child.as_str().len()))
}

fn reference_string_bytes(reference: &ExtractedReference) -> u64 {
    let owner = reference
        .owner
        .as_ref()
        .map_or(0, |owner| owner.as_str().len());
    usize_to_u64(owner)
        .saturating_add(usize_to_u64(reference.name.capacity()))
        .saturating_add(usize_to_u64(
            reference
                .resolution_name
                .as_ref()
                .map_or(0, String::capacity),
        ))
}

fn numerical_site_string_bytes(site: &ExtractedNumericalSite) -> u64 {
    usize_to_u64(site.id.as_str().len())
        .saturating_add(
            site.owner
                .as_ref()
                .map_or(0, |owner| usize_to_u64(owner.as_str().len())),
        )
        .saturating_add(usize_to_u64(site.operation.capacity()))
        .saturating_add(usize_to_u64(site.hazard.capacity()))
        .saturating_add(usize_to_u64(site.precision.capacity()))
        .saturating_add(usize_to_u64(site.expression_digest.as_str().len()))
        .saturating_add(usize_to_u64(site.provenance.capacity()))
        .saturating_add(usize_to_u64(site.unknowns.capacity()))
}

fn import_binding_string_bytes(binding: &ExtractedImportBinding) -> u64 {
    usize_to_u64(binding.module_specifier.capacity())
        .saturating_add(usize_to_u64(binding.imported_name.capacity()))
        .saturating_add(usize_to_u64(binding.local_name.capacity()))
}

fn vector_growth_bytes<T>() -> u64 {
    usize_to_u64(size_of::<T>()).saturating_mul(VECTOR_GROWTH_ALLOWANCE)
}

fn vector_bytes<T>(capacity: usize) -> u64 {
    usize_to_u64(size_of::<T>()).saturating_mul(usize_to_u64(capacity))
}

fn usize_to_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use codevetra_domain::{FileParseStatus, SymbolId};

    use super::{containment_string_bytes, native_output_limit, vector_bytes};
    use crate::{Containment, ExtractedFile, SourceLimits, SourceSnapshot};

    /// A fact-free output for a small Rust source and that source's retained-output limit.
    fn empty_output() -> (ExtractedFile, u64) {
        let limits =
            SourceLimits::new(1024).unwrap_or_else(|error| panic!("source limits failed: {error}"));
        let snapshot = SourceSnapshot::from_bytes("src/lib.rs", b"pub fn entry() {}\n", limits)
            .unwrap_or_else(|error| panic!("snapshot failed: {error}"));
        let limit = native_output_limit(snapshot.byte_size())
            .unwrap_or_else(|| panic!("output limit overflowed"));
        let file = ExtractedFile {
            file_id: snapshot.file_id().clone(),
            path: snapshot.path().clone(),
            language: snapshot.language(),
            content_hash: snapshot.content_hash().clone(),
            byte_size: snapshot.byte_size(),
            line_count: snapshot.line_count(),
            parse_status: FileParseStatus::Parsed,
            symbols: Vec::new(),
            containments: Vec::new(),
            references: Vec::new(),
            call_scope_sites: Vec::new(),
            javascript_member_calls: Vec::new(),
            resolution_abstentions: Vec::new(),
            local_type_scopes: Vec::new(),
            receiver_evidence: None,
            numerical_sites: Vec::new(),
            import_bindings: Vec::new(),
            has_inline_tests: false,
            test_search_text: String::new(),
            test_search_truncated: false,
            diagnostics: Vec::new(),
        };
        (file, limit)
    }

    /// `count` retained edges in an allocation of at least `capacity` slots.
    fn edges(count: usize, capacity: usize) -> Vec<Containment> {
        let parent = SymbolId::from_uuid_v8([1; 16]);
        let child = SymbolId::from_uuid_v8([2; 16]);
        let mut edges = Vec::with_capacity(capacity);
        edges.extend((0..count).map(|_| Containment {
            parent: parent.clone(),
            child: child.clone(),
        }));
        edges
    }

    #[test]
    fn unused_vector_capacity_alone_never_exceeds_the_retained_output_limit() {
        let (mut file, limit) = empty_output();
        file.containments = edges(4, 16 * 1024);
        assert!(file.modeled_retained_bytes() > limit);

        assert!(file.fits_retained_output(limit));
        assert_eq!(file.containments.len(), 4);
        assert!(file.containments.capacity() < 16 * 1024);
        assert!(file.modeled_retained_bytes() <= limit);
    }

    #[test]
    fn output_within_the_limit_keeps_its_allocation() {
        let (mut file, limit) = empty_output();
        file.containments = edges(4, 64);
        let capacity = file.containments.capacity();

        assert!(file.fits_retained_output(limit));
        assert_eq!(file.containments.capacity(), capacity);
    }

    #[test]
    fn retained_facts_over_the_limit_still_exceed_it() {
        let (mut file, limit) = empty_output();
        let edge_bytes = edges(1, 1)
            .iter()
            .fold(vector_bytes::<Containment>(1), |bytes, edge| {
                bytes + containment_string_bytes(edge)
            });
        let count = usize::try_from(limit / edge_bytes + 1)
            .unwrap_or_else(|error| panic!("edge count overflowed: {error}"));
        file.containments = edges(count, count);

        assert!(!file.fits_retained_output(limit));
        assert_eq!(file.containments.len(), count);
    }
}
