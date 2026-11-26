//! `decrypt(ciphertext)` / `decrypt(ciphertext, key)` built-in function
//!
//! Decrypts ciphertext using a decryptor function injected via [`ProviderContext`].
//! The CLI wires in the concrete implementation (e.g., AWS KMS) via `ProviderContext::decryptor`
//! before parsing begins.

#[cfg(test)]
mod tests {

    fn evaluate_builtin_with_config(
        name: &str,
        args: &[Value],
        config: &ProviderContext,
    ) -> Result<Value, crate::resolver::ResolutionError> {
        assert_eq!(name, "decrypt");
        let inventory = crate::parser::parse_syntax_inventory(
            "mock.Resource { comment = decrypt('ciphertext') }",
            std::path::Path::new("test.crn"),
        )
        .unwrap();
        let position = &inventory.syntax().secret_uses().allowed_positions()[0];
        let args = args
            .iter()
            .cloned()
            .map(crate::resource::PublicValue::admit)
            .collect::<Result<Vec<_>, _>>()?;
        position
            .decrypt(args, config)
            .map(|payload| Value::Deferred(DeferredValue::Secret(payload)))
    }
    use crate::parser::ProviderContext;
    use crate::resource::{
        ExpandedConcreteValue as ConcreteValue, ExpandedDeferredValue as DeferredValue,
        ExpandedValue as Value,
    };

    fn mock_config(decrypt_fn: crate::parser::DecryptorFn) -> ProviderContext {
        ProviderContext {
            decryptor: Some(decrypt_fn),
            resource_types: Default::default(),
            ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
        }
    }

    #[test]
    fn misplaced_decryptor_calls_never_run() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        for (expression, private_literal) in [
            (
                "decrypt(secret('F12_PRIVATE_CIPHERTEXT'))",
                "F12_PRIVATE_CIPHERTEXT",
            ),
            (
                "decrypt('public-ciphertext', secret('F12_PRIVATE_KEY'))",
                "F12_PRIVATE_KEY",
            ),
        ] {
            let called = Arc::new(AtomicBool::new(false));
            let called_by_decryptor = Arc::clone(&called);
            let config = mock_config(Arc::new(move |ciphertext, key| {
                called_by_decryptor.store(true, Ordering::Relaxed);
                Err(format!("decryptor rejected {ciphertext}; key={key:?}"))
            }));
            let error = crate::parser::parse_file(
                &format!("let value = {expression}"),
                std::path::Path::new("test.crn"),
                &config,
            )
            .and_then(|mut parsed| {
                crate::parser::resolve_resource_refs_with_config(&mut parsed, &config)?;
                Ok(parsed)
            })
            .unwrap_err();
            assert!(!called.load(Ordering::Relaxed));
            assert!(
                error
                    .to_string()
                    .contains(crate::resource::INSIDE_SECRET_MESSAGE)
            );
            assert!(!format!("{error:?} {error}").contains(private_literal));
        }
    }

    #[test]
    fn decrypt_with_mock_decryptor() {
        let config = mock_config(std::sync::Arc::new(|ciphertext, _key| {
            Ok(format!("decrypted:{ciphertext}"))
        }));

        let args = [Value::Concrete(ConcreteValue::String("AQICAHh".into()))];
        let result = evaluate_builtin_with_config("decrypt", &args, &config).unwrap();
        assert_eq!(
            result,
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("decrypted:AQICAHh".into())
                ))
            ))
        );
    }

    #[test]
    fn decrypt_with_key_argument() {
        let config = mock_config(std::sync::Arc::new(|ciphertext, key| {
            let key_str = key.unwrap_or("none");
            Ok(format!("decrypted:{ciphertext}:key={key_str}"))
        }));

        let args = vec![
            Value::Concrete(ConcreteValue::String("AQICAHh".into())),
            Value::Concrete(ConcreteValue::String("alias/my-key".into())),
        ];
        let result = evaluate_builtin_with_config("decrypt", &args, &config).unwrap();
        assert_eq!(
            result,
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("decrypted:AQICAHh:key=alias/my-key".into())
                ))
            ))
        );
    }

    #[test]
    fn decrypt_without_decryptor_returns_error() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());

        let args = [Value::Concrete(ConcreteValue::String("AQICAHh".into()))];
        let result = evaluate_builtin_with_config("decrypt", &args, &config);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("requires a configured provider")
        );
    }

    #[test]
    fn decrypt_dispatch_without_decryptor_returns_error() {
        let args = [Value::Concrete(ConcreteValue::String("AQICAHh".into()))];
        let result = crate::builtins::evaluate_builtin_to_value(
            "decrypt",
            &(args)
                .iter()
                .cloned()
                .map(|value| crate::resource::PublicValue::admit(value).unwrap())
                .collect::<Vec<_>>(),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("secret-position"));
    }

    #[test]
    fn decrypt_error_on_no_args() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let args: Vec<Value> = vec![];
        let result = evaluate_builtin_with_config("decrypt", &args, &config);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("expects 1 or 2 arguments")
        );
    }

    #[test]
    fn decrypt_error_on_too_many_args() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let args = vec![
            Value::Concrete(ConcreteValue::String("a".into())),
            Value::Concrete(ConcreteValue::String("b".into())),
            Value::Concrete(ConcreteValue::String("c".into())),
        ];
        let result = evaluate_builtin_with_config("decrypt", &args, &config);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("expects 1 or 2 arguments")
        );
    }

    #[test]
    fn decrypt_error_on_non_string_ciphertext() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let args = vec![Value::Concrete(ConcreteValue::Int(42))];
        let result = evaluate_builtin_with_config("decrypt", &args, &config);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("arguments must be strings")
        );
    }

    #[test]
    fn decrypt_error_on_non_string_key() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let args = vec![
            Value::Concrete(ConcreteValue::String("cipher".into())),
            Value::Concrete(ConcreteValue::Int(42)),
        ];
        let result = evaluate_builtin_with_config("decrypt", &args, &config);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("arguments must be strings")
        );
    }
}
