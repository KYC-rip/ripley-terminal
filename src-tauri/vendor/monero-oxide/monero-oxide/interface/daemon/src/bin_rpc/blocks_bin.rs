use core::{ops::RangeInclusive, future::Future};
use alloc::{borrow::ToOwned as _, format, vec, vec::Vec};

use monero_oxide::{
  transaction::{PotentiallyPruned, Transaction},
  block::Block,
};

use monero_interface::*;

use crate::{MAX_RESPONSE_SIZE, HttpTransport, MoneroDaemon};

use super::epee;

impl<T: HttpTransport> MoneroDaemon<T> {
  /// This MUST NOT be called with a start of `0`.
  ///
  /// This returns false if this methodology isn't applicable.
  async fn fetch_contiguous_blocks(
    &self,
    range: RangeInclusive<usize>,
    res: &mut Vec<UnvalidatedScannableBlock>,
  ) -> Result<bool, InterfaceError> {
    /*
      The following code uses `get_blocks.bin`, with the request specifying the `start_height`
      field. Monero only observes this field if it has a non-zero value, hence why we must bound
      the start is non-zero here. The caller is required to ensure they handle the zero case
      themselves.

      https://github.com/monero-project/monero/blob/b591866fcfed400bc89631686655aa769ec5f2dd
        /src/cryptonote_core/blockchain.cpp#L2745
    */
    if *range.start() == 0 {
      Err(InterfaceError::InternalError(
        "attempting to fetch contiguous blocks from 0".to_owned(),
      ))?;
    }

    let Some(requested_blocks_sub_one) = range.end().checked_sub(*range.start()) else {
      return Ok(true);
    };
    let Some(requested_blocks) = requested_blocks_sub_one.checked_add(1) else {
      Err(InterfaceError::InternalError(
        "requested more blocks than representable in a `usize`".to_owned(),
      ))?
    };
    res.reserve(requested_blocks);

    let Ok(mut start) = u64::try_from(*range.start()) else {
      Err(InterfaceError::InternalError("start block wasn't representable in a `u64`".to_owned()))?
    };
    let Ok(end) = u64::try_from(*range.end()) else {
      Err(InterfaceError::InternalError("end block wasn't representable in a `u64`".to_owned()))?
    };
    let Ok(mut remaining_blocks) = u64::try_from(requested_blocks) else {
      Err(InterfaceError::InternalError(
        "amount of requested blocks wasn't representable in a `u64`".to_owned(),
      ))?
    };

    let expected_request_header_len = 32;
    let expected_request_len = expected_request_header_len + 8 + 25;
    let mut request = Vec::with_capacity(expected_request_len);
    request.extend(epee::HEADER);
    request.push(epee::VERSION);
    request.push(3 << 2);

    request.push(epee_key_len!("prune"));
    request.extend("prune".as_bytes());
    #[expect(clippy::as_conversions)]
    request.push(epee::Type::Bool as u8);
    request.push(1);
    request.push(epee_key_len!("start_height"));
    request.extend("start_height".as_bytes());
    #[expect(clippy::as_conversions)]
    request.push(epee::Type::Uint64 as u8);
    debug_assert_eq!(expected_request_header_len, request.len());

    while start <= end {
      request.truncate(expected_request_header_len);

      request.extend(start.to_le_bytes());

      /*
        This field was introduced in Monero 0.18.4.3, with the relevant pull request being
        https://github.com/monero-project/monero/pull/9901. Older version of Monero will ignore
        this field and return as many blocks as it wants in response to our request. Newer versions
        of Monero won't waste our mutual bandwidth however.
      */
      request.push(epee_key_len!("max_block_count"));
      request.extend("max_block_count".as_bytes());
      #[expect(clippy::as_conversions)]
      request.push(epee::Type::Uint64 as u8);
      request.extend(remaining_blocks.to_le_bytes());

      debug_assert_eq!(expected_request_len, request.len());

      let epee = self.bin_call("get_blocks.bin", request.clone(), MAX_RESPONSE_SIZE).await?;

      let blocks_received = {
        let mut blocks_received = 0;
        let Some(blocks) = epee::extract_blocks_from_blocks_bin(&epee)? else {
          return Ok(false);
        };
        for block in blocks {
          res.push(block);
          blocks_received += 1;
          remaining_blocks -= 1;
          /*
            Manually implement a termination clause here as Monero will send _all_ blocks which fit
            in a response starting from the requested `start_height`, unless it respected
            `max_block_count`.
          */
          if remaining_blocks == 0 {
            break;
          }
        }
        blocks_received
      };
      if blocks_received == 0 {
        Err(InterfaceError::InvalidInterface(
          "received zero blocks when requesting multiple".to_owned(),
        ))?;
      }

      start = (end - remaining_blocks) + 1;
    }

    Ok(true)
  }
}

fn update_output_index<P: PotentiallyPruned>(
  next_ringct_output_index: &mut Option<u64>,
  output_index_for_first_ringct_output: &mut Option<u64>,
  tx: &Transaction<P>,
) -> Result<(), InterfaceError> {
  if !matches!(tx, Transaction::V1 { .. }) {
    if next_ringct_output_index.is_none() && (!tx.prefix().outputs.is_empty()) {
      Err(InterfaceError::InternalError(
        "RingCT transactions yet no RingCT output index".to_owned(),
      ))?;
    }

    // Populate the block's first RingCT output's index, if it wasn't already
    *output_index_for_first_ringct_output =
      output_index_for_first_ringct_output.or(*next_ringct_output_index);

    // Advance the next output index past this transaction
    if let Some(next_ringct_output_index) = next_ringct_output_index {
      *next_ringct_output_index = next_ringct_output_index
        .checked_add(
          u64::try_from(tx.prefix().outputs.len())
            .expect("amount of transaction outputs exceeded 2**64?"),
        )
        .ok_or_else(|| {
          InterfaceError::InvalidInterface("output index exceeded `u64::MAX`".to_owned())
        })?;
    }
  }

  Ok(())
}

async fn update_output_index_with_fetch<P: PotentiallyPruned, T: HttpTransport>(
  daemon: &MoneroDaemon<T>,
  next_ringct_output_index: &mut Option<u64>,
  output_index_for_first_ringct_output: &mut Option<u64>,
  tx_hash: [u8; 32],
  tx: &Transaction<P>,
) -> Result<(), InterfaceError> {
  if !matches!(tx, Transaction::V1 { .. }) {
    // If we don't currently have the initial output index, fetch it via this transaction
    if next_ringct_output_index.is_none() && (!tx.prefix().outputs.is_empty()) {
      let indexes = <MoneroDaemon<T> as ProvidesOutputs>::output_indexes(daemon, tx_hash).await?;
      if tx.prefix().outputs.len() != indexes.len() {
        Err(InterfaceError::InvalidInterface(format!(
          "TX had {} outputs yet `get_o_indexes` returned {}",
          tx.prefix().outputs.len(),
          indexes.len()
        )))?;
      }
      *next_ringct_output_index = Some(indexes[0]);
    }
  }

  update_output_index(next_ringct_output_index, output_index_for_first_ringct_output, tx)
}

async fn expand<T: HttpTransport>(
  daemon: &MoneroDaemon<T>,
  block: Block,
) -> Result<UnvalidatedScannableBlock, InterfaceError> {
  let transactions =
    ProvidesUnvalidatedTransactions::pruned_transactions(daemon, &block.transactions)
      .await
      .map_err(|e| match e {
        TransactionsError::InterfaceError(e) => e,
        TransactionsError::TransactionNotFound => InterfaceError::InvalidInterface(
          "daemon sent us a block it doesn't have the transactions for".to_owned(),
        ),
        TransactionsError::PrunedTransaction => InterfaceError::InternalError(
          "complaining about receiving a pruned transaction when".to_owned() +
            " requesting a pruned transaction",
        ),
      })?;
  let mut next_ringct_output_index = None;
  let mut output_index_for_first_ringct_output = None;
  update_output_index_with_fetch(
    daemon,
    &mut next_ringct_output_index,
    &mut output_index_for_first_ringct_output,
    block.miner_transaction().hash(),
    block.miner_transaction(),
  )
  .await?;
  for (hash, transaction) in block.transactions.iter().zip(&transactions) {
    update_output_index_with_fetch(
      daemon,
      &mut next_ringct_output_index,
      &mut output_index_for_first_ringct_output,
      *hash,
      transaction.as_ref(),
    )
    .await?;
  }
  Ok(UnvalidatedScannableBlock { block, transactions, output_index_for_first_ringct_output })
}

impl<T: HttpTransport> ProvidesUnvalidatedScannableBlocks for MoneroDaemon<T> {
  fn contiguous_scannable_blocks(
    &self,
    mut range: RangeInclusive<usize>,
  ) -> impl Send + Future<Output = Result<Vec<UnvalidatedScannableBlock>, InterfaceError>> {
    async move {
      let mut res = vec![];
      // Handle the exceptional case where we're also requesting the genesis block, which
      // `fetch_contiguous_blocks` cannot handle
      if *range.start() == 0 {
        res.push(ProvidesUnvalidatedScannableBlocks::scannable_block_by_number(self, 0).await?);
        range = 1 ..= *range.end();
      }
      let len_before_fetch = res.len();

      if !self.fetch_contiguous_blocks(range.clone(), &mut res).await? {
        // Update the range according to any blocks successfully fetched with this methodology
        let len_successfully_fetched =
          res.len().checked_sub(len_before_fetch).ok_or_else(|| {
            InterfaceError::InternalError(
              "`fetch_contiguous_blocks` shortened the length of `res`".to_owned(),
            )
          })?;
        let Some(new_start) = (*range.start()).checked_add(len_successfully_fetched) else {
          // If the new start is unrepresentable, it exceeds the representable end
          return Ok(res);
        };
        range = new_start ..= *range.end();

        // Fall back to what's presumably JSON methods
        for block in ProvidesUnvalidatedBlockchain::contiguous_blocks(self, range).await? {
          res.push(expand(self, block).await?);
        }
      }
      Ok(res)
    }
  }

  fn scannable_block(
    &self,
    hash: [u8; 32],
  ) -> impl Send + Future<Output = Result<UnvalidatedScannableBlock, InterfaceError>> {
    async move {
      let block = <Self as ProvidesUnvalidatedBlockchain>::block(self, hash).await?;
      expand(self, block).await
    }
  }

  fn scannable_block_by_number(
    &self,
    number: usize,
  ) -> impl Send + Future<Output = Result<UnvalidatedScannableBlock, InterfaceError>> {
    async move {
      ProvidesUnvalidatedScannableBlocks::scannable_block(
        self,
        ProvidesUnvalidatedBlockchain::block_hash(self, number).await?,
      )
      .await
    }
  }
}

impl<T: HttpTransport> MoneroDaemon<T> {
  /// Opt-in FAST bulk fetch of scannable blocks via `get_blocks.bin`, TRUSTING the
  /// daemon for transaction content. See
  /// [`super::epee::extract_scannable_blocks_trusting_node`] for the full security
  /// model: output ownership is still proven cryptographically (ECDH), so a node
  /// cannot fabricate spendable funds; the residual trust is that the node does not
  /// hide/alter transactions.
  ///
  /// Unlike the validated [`ProvidesScannableBlocks`] path, this does NOT require the
  /// node to return a per-transaction prunable hash (monero issue #10120), so it
  /// avoids the slow per-block JSON fallback that those nodes otherwise force. The
  /// global output indices are taken from the daemon's own `get_blocks.bin` response.
  ///
  /// Returns an error if the node does not serve `get_blocks.bin`, so callers can
  /// fall back to the validated path. This MUST NOT be called with a start of `0`,
  /// and MUST be gated behind explicit user opt-in.
  pub async fn bulk_scannable_blocks_trusting_node(
    &self,
    range: RangeInclusive<usize>,
  ) -> Result<Vec<ScannableBlock>, InterfaceError> {
    if *range.start() == 0 {
      Err(InterfaceError::InternalError(
        "attempting to fetch contiguous blocks from 0".to_owned(),
      ))?;
    }
    let Some(requested_blocks_sub_one) = range.end().checked_sub(*range.start()) else {
      return Ok(vec![]);
    };
    let Some(requested_blocks) = requested_blocks_sub_one.checked_add(1) else {
      Err(InterfaceError::InternalError(
        "requested more blocks than representable in a `usize`".to_owned(),
      ))?
    };
    let mut res = Vec::with_capacity(requested_blocks);

    let Ok(mut start) = u64::try_from(*range.start()) else {
      Err(InterfaceError::InternalError("start block wasn't representable in a `u64`".to_owned()))?
    };
    let Ok(end) = u64::try_from(*range.end()) else {
      Err(InterfaceError::InternalError("end block wasn't representable in a `u64`".to_owned()))?
    };
    let Ok(mut remaining_blocks) = u64::try_from(requested_blocks) else {
      Err(InterfaceError::InternalError(
        "amount of requested blocks wasn't representable in a `u64`".to_owned(),
      ))?
    };

    let expected_request_header_len = 32;
    let expected_request_len = expected_request_header_len + 8 + 25;
    let mut request = Vec::with_capacity(expected_request_len);
    request.extend(epee::HEADER);
    request.push(epee::VERSION);
    request.push(3 << 2);

    request.push(epee_key_len!("prune"));
    request.extend("prune".as_bytes());
    #[expect(clippy::as_conversions)]
    request.push(epee::Type::Bool as u8);
    request.push(1);
    request.push(epee_key_len!("start_height"));
    request.extend("start_height".as_bytes());
    #[expect(clippy::as_conversions)]
    request.push(epee::Type::Uint64 as u8);
    debug_assert_eq!(expected_request_header_len, request.len());

    while start <= end {
      request.truncate(expected_request_header_len);
      request.extend(start.to_le_bytes());

      request.push(epee_key_len!("max_block_count"));
      request.extend("max_block_count".as_bytes());
      #[expect(clippy::as_conversions)]
      request.push(epee::Type::Uint64 as u8);
      request.extend(remaining_blocks.to_le_bytes());
      debug_assert_eq!(expected_request_len, request.len());

      let epee = self.bin_call("get_blocks.bin", request.clone(), MAX_RESPONSE_SIZE).await?;

      let Some(blocks) = epee::extract_scannable_blocks_trusting_node(&epee)? else {
        return Err(InterfaceError::InvalidInterface(
          "node returned no blocks for get_blocks.bin".to_owned(),
        ));
      };
      if blocks.is_empty() {
        Err(InterfaceError::InvalidInterface(
          "received zero blocks when requesting multiple".to_owned(),
        ))?;
      }
      for block in blocks {
        res.push(block);
        remaining_blocks -= 1;
        // Monero sends every block that fits in a response from `start_height`,
        // unless it respected `max_block_count`; stop once the range is filled.
        if remaining_blocks == 0 {
          break;
        }
      }

      start = (end - remaining_blocks) + 1;
    }

    Ok(res)
  }

  /// Like [`Self::bulk_scannable_blocks_trusting_node`], but performs a SINGLE
  /// `get_blocks.bin` call starting at `start` (hinting `max_block_count = hint_count`)
  /// and **keeps every contiguous block the daemon returns** up to `max_end` instead of
  /// discarding surplus blocks when a daemon (`monerod < 0.18.4.3`) ignores
  /// `max_block_count`.
  ///
  /// Returns `(blocks, server_ignored_limit)` where `server_ignored_limit` is `true`
  /// when the daemon returned strictly more blocks than requested (`hint_count` clamped
  /// to `max_end - start + 1`).
  pub async fn bulk_scannable_blocks_trusting_node_greedy(
    &self,
    start: usize,
    max_end: usize,
    hint_count: usize,
  ) -> Result<(Vec<ScannableBlock>, bool), InterfaceError> {
    if start == 0 {
      Err(InterfaceError::InternalError(
        "attempting to fetch contiguous blocks from 0".to_owned(),
      ))?;
    }
    let Some(span_sub_one) = max_end.checked_sub(start) else {
      return Ok((vec![], false));
    };
    let Some(max_possible) = span_sub_one.checked_add(1) else {
      Err(InterfaceError::InternalError(
        "requested more blocks than representable in a `usize`".to_owned(),
      ))?
    };
    let requested = hint_count.max(1).min(max_possible);

    let Ok(start_u64) = u64::try_from(start) else {
      Err(InterfaceError::InternalError("start block wasn't representable in a `u64`".to_owned()))?
    };
    let Ok(requested_u64) = u64::try_from(requested) else {
      Err(InterfaceError::InternalError(
        "amount of requested blocks wasn't representable in a `u64`".to_owned(),
      ))?
    };

    let expected_request_header_len = 32;
    let expected_request_len = expected_request_header_len + 8 + 25;
    let mut request = Vec::with_capacity(expected_request_len);
    request.extend(epee::HEADER);
    request.push(epee::VERSION);
    request.push(3 << 2);

    request.push(epee_key_len!("prune"));
    request.extend("prune".as_bytes());
    #[expect(clippy::as_conversions)]
    request.push(epee::Type::Bool as u8);
    request.push(1);
    request.push(epee_key_len!("start_height"));
    request.extend("start_height".as_bytes());
    #[expect(clippy::as_conversions)]
    request.push(epee::Type::Uint64 as u8);
    debug_assert_eq!(expected_request_header_len, request.len());

    request.extend(start_u64.to_le_bytes());

    request.push(epee_key_len!("max_block_count"));
    request.extend("max_block_count".as_bytes());
    #[expect(clippy::as_conversions)]
    request.push(epee::Type::Uint64 as u8);
    request.extend(requested_u64.to_le_bytes());
    debug_assert_eq!(expected_request_len, request.len());

    let epee = self.bin_call("get_blocks.bin", request, MAX_RESPONSE_SIZE).await?;

    let Some(mut blocks) = epee::extract_scannable_blocks_trusting_node(&epee)? else {
      return Err(InterfaceError::InvalidInterface(
        "node returned no blocks for get_blocks.bin".to_owned(),
      ));
    };
    if blocks.is_empty() {
      Err(InterfaceError::InvalidInterface(
        "received zero blocks when requesting multiple".to_owned(),
      ))?;
    }
    let server_ignored_limit = blocks.len() > requested;
    if blocks.len() > max_possible {
      blocks.truncate(max_possible);
    }

    Ok((blocks, server_ignored_limit))
  }

  /// Height-bounded, cryptographically validated bulk fetch using `get_blocks_by_height.bin`
  /// + batched `get_transactions(prune=true)` + a SINGLE `get_o_indexes.bin` for the entire
  /// contiguous range.
  ///
  /// Unlike `get_blocks.bin` (whose `max_block_count` was only added in `monerod` 0.18.4.3 and
  /// is ignored by older nodes, causing multi-MB timeouts over Tor/Whonix), `get_blocks_by_height.bin`
  /// honors the exact height list on EVERY `monerod` version (including restricted RPC up to 100
  /// blocks) and cuts per-block round-trips by ~10–40x.
  pub async fn bulk_scannable_blocks_by_height(
    &self,
    range: RangeInclusive<usize>,
  ) -> Result<Vec<ScannableBlock>, InterfaceError> {
    let Some(span_sub_one) = range.end().checked_sub(*range.start()) else {
      return Ok(vec![]);
    };
    let count = span_sub_one.checked_add(1).ok_or_else(|| {
      InterfaceError::InternalError("height range overflow".to_owned())
    })?;
    let start_u64 = u64::try_from(*range.start())
      .map_err(|_| InterfaceError::InternalError("start height overflow".to_owned()))?;
    let end_u64 = u64::try_from(*range.end())
      .map_err(|_| InterfaceError::InternalError("end height overflow".to_owned()))?;

    let mut request = Vec::with_capacity(19 + 8 + count * 8);
    request.extend(epee::HEADER);
    request.push(epee::VERSION);
    request.push(1 << 2);
    request.push(epee_key_len!("heights"));
    request.extend("heights".as_bytes());
    #[expect(clippy::as_conversions)]
    request.push((epee::Type::Uint64 as u8) | (epee::Array::Array as u8));
    let count_u64 = u64::try_from(count)
      .map_err(|_| InterfaceError::InternalError("height count overflow".to_owned()))?;
    request.extend(((count_u64 << 2) | 0b11).to_le_bytes());
    for h in start_u64 ..= end_u64 {
      request.extend(h.to_le_bytes());
    }

    let epee = self.bin_call("get_blocks_by_height.bin", request, MAX_RESPONSE_SIZE).await?;
    let blocks = epee::extract_blocks_by_height(&epee)?;
    if blocks.len() != count {
      return Err(InterfaceError::InvalidInterface(format!(
        "`get_blocks_by_height.bin` returned {} blocks for {} requested heights",
        blocks.len(),
        count,
      )));
    }

    // Batch-fetch all pruned transactions for the entire range in minimal RPCs.
    let all_hashes: Vec<[u8; 32]> =
      blocks.iter().flat_map(|b| b.transactions.iter().copied()).collect();
    let all_txs = if all_hashes.is_empty() {
      vec![]
    } else {
      ProvidesUnvalidatedTransactions::pruned_transactions(self, &all_hashes)
        .await
        .map_err(|e| match e {
          TransactionsError::InterfaceError(e) => e,
          TransactionsError::TransactionNotFound => InterfaceError::InvalidInterface(
            "daemon sent a block whose transaction could not be fetched".to_owned(),
          ),
          TransactionsError::PrunedTransaction => InterfaceError::InternalError(
            "unexpected pruned transaction error when requesting pruned transactions".to_owned(),
          ),
        })?
    };
    if all_txs.len() != all_hashes.len() {
      return Err(InterfaceError::InvalidInterface(
        "daemon returned a distinct amount of pruned transactions than requested".to_owned(),
      ));
    }

    // Walk contiguous blocks in order with ONE shared `next_ringct_output_index` cursor:
    // fetches `get_o_indexes.bin` only ONCE for the first RingCT output in the entire batch.
    let mut tx_iter = all_txs.into_iter();
    let mut next_ringct_output_index: Option<u64> = None;
    let mut result = Vec::with_capacity(blocks.len());

    for block in blocks {
      let mut output_index_for_first_ringct_output = None;
      update_output_index_with_fetch(
        self,
        &mut next_ringct_output_index,
        &mut output_index_for_first_ringct_output,
        block.miner_transaction().hash(),
        block.miner_transaction(),
      )
      .await?;

      let mut verified_txs = Vec::with_capacity(block.transactions.len());
      for hash in &block.transactions {
        let tx = tx_iter.next().ok_or_else(|| {
          InterfaceError::InternalError("transaction iterator exhausted early".to_owned())
        })?;
        let verified = tx.verify_as_possible(*hash).map_err(|_| {
          InterfaceError::InvalidInterface(
            "daemon returned transaction whose hash did not match block".to_owned(),
          )
        })?;
        update_output_index_with_fetch(
          self,
          &mut next_ringct_output_index,
          &mut output_index_for_first_ringct_output,
          *hash,
          &verified,
        )
        .await?;
        verified_txs.push(verified);
      }

      result.push(ScannableBlock {
        block,
        transactions: verified_txs,
        output_index_for_first_ringct_output,
      });
    }

    Ok(result)
  }
}
