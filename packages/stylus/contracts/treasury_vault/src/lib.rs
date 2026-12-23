#![cfg_attr(all(target_arch = "wasm32", not(feature = "export-abi")), no_main)]

#[cfg(any(target_arch = "wasm32", feature = "export-abi"))]
extern crate alloc;

/// Pure logic, testable on host.
pub mod logic;

#[cfg(any(target_arch = "wasm32", feature = "export-abi"))]
pub mod contract {
    use alloy_primitives::{Address, U256};
    use alloy_sol_types::{sol, SolCall};
    use stylus_sdk::{
        call, contract, evm, msg,
        prelude::*,
        storage::{StorageAddress, StorageBool, StorageMap, StorageU256},
    };

    use super::logic;
    use strategy::{strategy_deposit, strategy_withdraw, try_strategy_balance_of};

    mod strategy;

    // ── ERC-20 (USDC) ──
    sol! {
        interface IERC20 {
            function transferFrom(address from, address to, uint256 amount) external returns (bool);
            function transfer(address to, uint256 amount) external returns (bool);
            function approve(address spender, uint256 amount) external returns (bool);
            function balanceOf(address account) external view returns (uint256);
        }
    }

    // ── Events ──

    sol! {
        event TreasuryInitialized(address indexed admin, address indexed usdc);
        event Deposit(
            address indexed account,
            uint256 assets,
            uint256 shares,
            uint256 total_assets,
            uint256 total_shares
        );
        event Redeem(
            address indexed account,
            address indexed to,
            uint256 shares,
            uint256 assets
        );
        event YieldRealized(uint256 added_assets, uint256 total_assets);
        event YieldLossRecognized(uint256 lost_assets, uint256 total_assets);
        event StrategyUpdated(address indexed old_strategy, address indexed new_strategy);
        event StrategyDropped(address indexed strategy, uint256 lost_assets, uint256 total_assets);
        event StrategyDeployed(address indexed strategy, uint256 amount);
        event StrategyWithdrawn(address indexed strategy, uint256 amount);
        event OwnershipTransferStarted(address indexed previous_owner, address indexed new_owner);
        event OwnershipTransferred(address indexed previous_owner, address indexed new_owner);
    }

    // ── Storage ──

    #[storage]
    #[entrypoint]
    pub struct TreasuryVault {
        /// Admin account.
        pub owner: StorageAddress,
        /// Yield asset (USDC).
        pub usdc: StorageAddress,
        /// Active external strategy.
        pub strategy: StorageAddress,
        /// Assets under management in USDC.
        pub total_assets: StorageU256,
        /// Outstanding shares.
        pub total_shares: StorageU256,
        /// Participaciones por tenedor.
        ///
        /// Sin este libro mayor, `total_shares` es un contador global y cualquiera puede
        /// canjear las participaciones de todos. Es la guarda que impide vaciar el vault.
        pub shares_of: StorageMap<Address, StorageU256>,
        /// Último valor medido en la estrategia, en USDC.
        pub strategy_deployed: StorageU256,
        /// Bloquea depósitos y canjes.
        pub paused: StorageBool,
        /// Administrador nominado pendiente de aceptar (multisig).
        pub pending_owner: StorageAddress,
    }

    // ── Helpers ────

    impl TreasuryVault {
        fn usdc_balance(&self, token: Address, who: Address) -> U256 {
            let call = IERC20::balanceOfCall { account: who };
            let data = call.abi_encode();
            match call::static_call(self, token, &data) {
                Ok(out) => read_u256(&out),
                Err(_) => U256::ZERO,
            }
        }

        /// Reconciles total assets against the strategy balance (yield or loss) without
        /// touching shares. Infallible: no strategy or a failed read skips accrual and
        /// keeps the previous accounting.
        fn accrue_yield(&mut self) {
            let strategy = self.strategy.get();
            let read = try_strategy_balance_of(&*self, strategy);
            self.apply_accrual(read);
        }

        /// Applies an already-read strategy balance to the accounting.
        fn apply_accrual(&mut self, read: logic::BalanceRead) {
            let reconciled =
                match logic::accrue(self.total_assets.get(), self.strategy_deployed.get(), read) {
                    Some(r) => r,
                    None => return,
                };
            match reconciled.delta {
                logic::YieldDelta::None => return,
                logic::YieldDelta::Gain(added_assets) => evm::log(YieldRealized {
                    added_assets,
                    total_assets: reconciled.total_assets,
                }),
                logic::YieldDelta::Loss(lost_assets) => evm::log(YieldLossRecognized {
                    lost_assets,
                    total_assets: reconciled.total_assets,
                }),
            }
            self.total_assets.set(reconciled.total_assets);
            self.strategy_deployed.set(reconciled.deployed);
        }

        /// Pulls `amount` from the strategy. Callers must have accrued first.
        fn withdraw_and_record(&mut self, strategy: Address, amount: U256) -> Result<(), Vec<u8>> {
            let usdc = self.usdc.get();
            let before = self.usdc_balance(usdc, contract::address());
            let received = strategy_withdraw(&mut *self, strategy, amount)?;
            let after = self.usdc_balance(usdc, contract::address());
            if received.is_zero() && after <= before {
                return Err(b"strategy_not_credited".to_vec());
            }

            let deployed = self.strategy_deployed.get();
            self.strategy_deployed
                .set(logic::deployed_after_withdraw(deployed, received));
            evm::log(StrategyWithdrawn { strategy, amount });
            Ok(())
        }

        fn require_admin(&self) -> Result<(), Vec<u8>> {
            if msg::sender() != self.owner.get() {
                return Err(b"not_admin".to_vec());
            }
            Ok(())
        }

        fn require_not_paused(&self) -> Result<(), Vec<u8>> {
            if self.paused.get() {
                return Err(b"paused".to_vec());
            }
            Ok(())
        }
    }

    // ── Public interface ──

    #[public]
    impl TreasuryVault {
        /// One-shot initializer.
        pub fn init(&mut self, usdc: Address) -> Result<(), Vec<u8>> {
            if self.owner.get() != Address::ZERO {
                return Err(b"already_initialized".to_vec());
            }
            self.owner.set(msg::sender());
            self.usdc.set(usdc);
            self.total_assets.set(U256::ZERO);
            self.total_shares.set(U256::ZERO);
            self.strategy_deployed.set(U256::ZERO);
            self.paused.set(false);
            evm::log(TreasuryInitialized {
                admin: msg::sender(),
                usdc,
            });
            Ok(())
        }

        // ── Share vault ──

        /// Price per share: total_assets / total_shares (*1e18); 1e18 if empty.
        pub fn price_per_share(&self) -> U256 {
            let shares = self.total_shares.get();
            if shares.is_zero() {
                return U256::from(1_000_000_000_000_000_000u128); // 1e18
            }
            (self.total_assets.get() * U256::from(1_000_000_000_000_000_000u128)) / shares
        }

        pub fn total_assets(&self) -> U256 {
            self.total_assets.get()
        }

        pub fn total_shares(&self) -> U256 {
            self.total_shares.get()
        }

        /// Shares held by an account.
        pub fn shares_of(&self, account: Address) -> U256 {
            self.shares_of.get(account)
        }

        pub fn strategy_deployed(&self) -> U256 {
            self.strategy_deployed.get()
        }

        /// Mints shares for deposited USDC. CEI pattern applied.
        pub fn deposit(&mut self, assets: U256) -> Result<U256, Vec<u8>> {
            self.require_not_paused()?;
            if assets.is_zero() {
                return Err(b"zero_assets".to_vec());
            }

            // Accrue strategy yield/loss before pricing the new shares.
            self.accrue_yield();
            let total = self.total_assets.get();
            let shares = logic::shares_for_deposit(assets, total, self.total_shares.get())
                .map_err(|e| e.to_vec())?;

            self.total_assets.set(total + assets);
            let new_shares = self.total_shares.get() + shares;
            self.total_shares.set(new_shares);

            // Credit shares to depositor.
            let holder = msg::sender();
            let holder_shares = self.shares_of.get(holder) + shares;
            self.shares_of.setter(holder).set(holder_shares);

            // Pull USDC from depositor.
            let usdc = self.usdc.get();
            let data = IERC20::transferFromCall {
                from: msg::sender(),
                to: contract::address(),
                amount: assets,
            }
            .abi_encode();
            call::call(&mut *self, usdc, &data).map_err(|_| b"transferFrom_failed".to_vec())?;

            // Verify transfer.
            let got = self.usdc_balance(usdc, contract::address());
            if got < assets {
                return Err(b"usdc_not_transferred".to_vec());
            }

            evm::log(Deposit {
                account: msg::sender(),
                assets,
                shares,
                total_assets: total + assets,
                total_shares: new_shares,
            });
            Ok(shares)
        }

        /// Burns caller's shares and returns USDC. Withdraws shortfall from strategy.
        /// CEI pattern applied. Burns only from caller's balance to prevent unauthorized draining.
        pub fn redeem_shares(&mut self, shares: U256, to: Address) -> Result<U256, Vec<u8>> {
            self.require_not_paused()?;
            if shares.is_zero() {
                return Err(b"zero_shares".to_vec());
            }
            let holder = msg::sender();
            let holder_shares = self.shares_of.get(holder);
            if shares > holder_shares {
                return Err(b"insufficient_shares".to_vec());
            }
            let current_shares = self.total_shares.get();
            if shares > current_shares {
                return Err(b"insufficient_total_shares".to_vec());
            }
            if to == Address::ZERO {
                return Err(b"zero_to".to_vec());
            }
            // Accrue strategy yield/loss before pricing the redemption.
            self.accrue_yield();
            let assets = logic::assets_for_redeem(shares, self.total_assets.get(), current_shares)
                .map_err(|e| e.to_vec())?;

            self.total_shares.set(current_shares - shares);
            self.shares_of.setter(holder).set(holder_shares - shares);
            let new_assets = self.total_assets.get().saturating_sub(assets);
            self.total_assets.set(new_assets);

            // Withdraw from strategy if idle balance is insufficient.
            let usdc = self.usdc.get();
            let idle = self.usdc_balance(usdc, contract::address());
            let shortfall = logic::withdraw_shortfall(assets, idle);
            if !shortfall.is_zero() {
                let strategy = self.strategy.get();
                let received = strategy_withdraw(&mut *self, strategy, shortfall)?;
                let deployed = self.strategy_deployed.get();
                self.strategy_deployed
                    .set(logic::deployed_after_withdraw(deployed, received));
            }

            // Transfer USDC to destination.
            let call = IERC20::transferCall { to, amount: assets }.abi_encode();
            call::call(&mut *self, usdc, &call).map_err(|_| b"transfer_failed".to_vec())?;

            evm::log(Redeem {
                account: msg::sender(),
                to,
                shares,
                assets,
            });
            Ok(assets)
        }

        // ── Yield strategy ──

        /// Deploys idle USDC to active strategy. Admin only.
        pub fn deploy_to_strategy(&mut self, amount: U256) -> Result<(), Vec<u8>> {
            self.require_admin()?;
            let strategy = self.strategy.get();
            let usdc = self.usdc.get();
            let idle = self.usdc_balance(usdc, contract::address());
            logic::validate_deploy_amount(amount, idle)?;

            // Approve strategy to spend vault's USDC.
            let approve = IERC20::approveCall {
                spender: strategy,
                amount,
            }
            .abi_encode();
            call::call(&mut *self, usdc, &approve)
                .map_err(|_| b"approve_strategy_failed".to_vec())?;

            let before = try_strategy_balance_of(&*self, strategy);
            strategy_deposit(&mut *self, strategy, amount)?;
            let after = try_strategy_balance_of(&*self, strategy);
            logic::validate_credit(before, after).map_err(|e| e.to_vec())?;

            let deployed = self.strategy_deployed.get() + amount;
            self.strategy_deployed.set(deployed);
            evm::log(StrategyDeployed { strategy, amount });
            Ok(())
        }

        /// Withdraws USDC from strategy to vault, accruing yield or loss first.
        /// Admin only.
        pub fn withdraw_from_strategy(&mut self, amount: U256) -> Result<(), Vec<u8>> {
            self.require_admin()?;
            if amount.is_zero() {
                return Ok(());
            }
            let strategy = self.strategy.get();
            let read = try_strategy_balance_of(&*self, strategy);
            logic::require_readable(read).map_err(|e| e.to_vec())?;
            self.apply_accrual(read);
            self.withdraw_and_record(strategy, amount)
        }

        /// Fully drains active strategy. One balance read feeds both the accrual
        /// and the withdrawn amount; fails if the balance is unreadable.
        pub fn withdraw_all_from_strategy(&mut self) -> Result<(), Vec<u8>> {
            self.require_admin()?;
            let strategy = self.strategy.get();
            if strategy == Address::ZERO {
                return Ok(());
            }
            let read = try_strategy_balance_of(&*self, strategy);
            let all = logic::drain_amount(read).map_err(|e| e.to_vec())?;
            self.apply_accrual(read);
            if all.is_zero() {
                return Ok(());
            }
            self.withdraw_and_record(strategy, all)
        }

        /// Accrues the strategy balance change (yield or loss) into total assets.
        /// Admin only, not pause-gated. Same accrual as deposit and redeem.
        pub fn realize_yield(&mut self) -> Result<(), Vec<u8>> {
            self.require_admin()?;
            self.accrue_yield();
            Ok(())
        }

        /// Sets active strategy. Admin only. Fails while the current one holds funds.
        pub fn set_strategy(&mut self, strategy: Address) -> Result<(), Vec<u8>> {
            self.require_admin()?;
            let old = self.strategy.get();
            if strategy == old {
                return Ok(());
            }
            let read = try_strategy_balance_of(&*self, old);
            logic::validate_strategy_change(self.strategy_deployed.get(), read)
                .map_err(|e| e.to_vec())?;
            self.strategy.set(strategy);
            evm::log(StrategyUpdated {
                old_strategy: old,
                new_strategy: strategy,
            });
            Ok(())
        }

        /// Emergency: disconnects a broken strategy and records what was deployed
        /// there as lost. Moves no funds. Admin only.
        pub fn drop_strategy(&mut self) -> Result<(), Vec<u8>> {
            self.require_admin()?;
            let strategy = self.strategy.get();
            if strategy == Address::ZERO {
                return Err(b"strategy_not_set".to_vec());
            }
            let lost_assets = self.strategy_deployed.get();
            let total_assets = logic::write_off(self.total_assets.get(), lost_assets);
            self.total_assets.set(total_assets);
            self.strategy_deployed.set(U256::ZERO);
            self.strategy.set(Address::ZERO);
            evm::log(StrategyDropped {
                strategy,
                lost_assets,
                total_assets,
            });
            Ok(())
        }

        /// Pauses deposits and redemptions. Admin only.
        pub fn set_paused(&mut self, paused: bool) -> Result<(), Vec<u8>> {
            self.require_admin()?;
            self.paused.set(paused);
            Ok(())
        }

        // ── Governance ──

        /// Nominates a new admin (two-step). Admin only.
        pub fn transfer_ownership(&mut self, new_owner: Address) -> Result<(), Vec<u8>> {
            self.require_admin()?;
            if new_owner == Address::ZERO {
                return Err(b"zero_owner".to_vec());
            }
            self.pending_owner.set(new_owner);
            evm::log(OwnershipTransferStarted {
                previous_owner: msg::sender(),
                new_owner,
            });
            Ok(())
        }

        /// Accepts admin nomination.
        pub fn accept_ownership(&mut self) -> Result<(), Vec<u8>> {
            let pending = self.pending_owner.get();
            if msg::sender() != pending {
                return Err(b"not_pending_owner".to_vec());
            }
            let previous = self.owner.get();
            self.owner.set(pending);
            self.pending_owner.set(Address::ZERO);
            evm::log(OwnershipTransferred {
                previous_owner: previous,
                new_owner: pending,
            });
            Ok(())
        }

        // ── Read-only ──

        pub fn strategy(&self) -> Address {
            self.strategy.get()
        }

        pub fn usdc(&self) -> Address {
            self.usdc.get()
        }

        pub fn pending_owner(&self) -> Address {
            self.pending_owner.get()
        }
    }

    fn read_u256(data: &[u8]) -> U256 {
        if data.len() < 32 {
            return U256::ZERO;
        }
        U256::from_be_slice(&data[..32])
    }
}
