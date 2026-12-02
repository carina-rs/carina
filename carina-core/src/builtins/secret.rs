//! Intrinsics are evaluated only by the attribute evaluator.
#[cfg(test)]
mod tests {
    #[test]
    fn public_builtin_evaluator_rejects_intrinsics() {
        let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        for name in ["secret", "decrypt"] {
            let error = crate::builtins::evaluate_builtin_to_value::<
                crate::resource::AbsoluteBindingAddress,
            >(name, &[], &config)
            .unwrap_err();
            assert!(error.to_string().contains("secret-position"));
        }
    }
}
