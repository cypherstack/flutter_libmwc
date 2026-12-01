import 'dart:convert';
import 'dart:ffi';

import 'package:decimal/decimal.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter_libmwc/models/transaction.dart';
import 'package:flutter_libmwc/mwc.dart' as lib_mwc;
import 'package:mutex/mutex.dart';

class BadMWCHTTPAddressException implements Exception {
  final String? message;

  BadMWCHTTPAddressException({this.message});

  @override
  String toString() {
    return "BadMWCHTTPAddressException: $message";
  }
}

abstract class ListenerManager {
  /// The registered native listener, as an opaque id.
  static Pointer<Void>? pointer;

  /// The wallet that started [pointer], or null for a listener this isolate
  /// did not start, such as one left running across a hot restart.
  static String? wallet;
  static String? preferredWallet;

  /// When [preferredWallet] last started, checked or stopped its listener,
  /// on [Libmwc.listenerElapsed].
  static Duration? preferredWalletSeen;

  /// Why the most recent listener that ended on its own ended, as the native
  /// side reported it when the listener was released.
  static String? lastExitError;

  static bool owns(String candidate) =>
      pointer != null && wallet == candidate;
}

/// What [Libmwc.startMwcMqsListener] did.
enum MwcMqsListenerStartResult {
  /// A new listener was started for the wallet and its worker is running.
  started,

  /// The wallet's listener was already running.
  reused,

  /// Another wallet's running listener was left in place.
  keptOtherWallet,

  /// Nothing was started: the preferred wallet's listener is recovering.
  deferredToPreferredWallet,
}

/// State of a native listener handle, as `mwc_rust_mwcmqs_listener_status`
/// reports it.
abstract class MwcMqsListenerStatus {
  static const starting = 0;
  static const running = 1;
  static const stopping = 2;
  static const exited = 3;
}

/// The native listener calls, replaceable in tests.
@visibleForTesting
class MwcMqsListenerNative {
  const MwcMqsListenerNative();

  /// Starts a listener and returns its id, or 0 on failure.
  int start(String wallet, String mwcmqsConfig) =>
      lib_mwc.mwcMqsListenerStart(wallet, mwcmqsConfig).address;

  /// The process's registered listener, or 0.
  int current() => lib_mwc.mwcMqsListenerCurrent().address;

  int status(int listener) =>
      lib_mwc.mwcMqsListenerStatus(Pointer<Void>.fromAddress(listener));

  /// Stops a listener. Once `stopped` is true the listener is released;
  /// `error` is why the listener ended, if it ended on its own.
  Future<({bool stopped, String? error})> stop(int listener) async {
    final result = jsonDecode(await compute(_stop, listener)) as Map;
    return (
      stopped: result['stopped'] == true,
      error: result['error'] as String?,
    );
  }

  static String _stop(int listener) =>
      lib_mwc.mwcMqsListenerStop(Pointer<Void>.fromAddress(listener));
}

bool isMwcNativeError(String result) =>
    RegExp(r'^error(?:\s|:|$)', caseSensitive: false)
        .hasMatch(result.trimLeft());

bool isMwcDecodeFailure(String result) {
  if (isMwcNativeError(result)) return true;
  try {
    final decoded = jsonDecode(result);
    return decoded is Map && decoded['success'] == false;
  } catch (_) {
    return false;
  }
}

bool parseMwcFinalizePosted(String result) {
  final outer = jsonDecode(result) as List<dynamic>;
  if (outer.length < 2 || outer[1] is! String) {
    return true;
  }
  try {
    final metadata = jsonDecode(outer[1] as String);
    return metadata is! Map<String, dynamic> || metadata['posted'] != false;
  } on FormatException {
    // Older native builds returned an escaped pseudo-JSON value here. The
    // app ignored that metadata, so preserve its successful-finalize behavior.
    return true;
  }
}

///
/// Wrapped up calls to flutter_libmwc.
///
/// Should all be static calls (no state stored in this class)
///
abstract class Libmwc {
  static final Mutex m = Mutex();

  ///
  /// Check if [address] is a valid mwc address according to libmwc
  ///
  static bool validateSendAddress({required String address}) {
    return int.tryParse(lib_mwc.validateSendAddress(address)) == 1;
  }

  ///
  /// Fetch the mnemonic For a new wallet (Only used in the example app)
  ///
  // TODO: ensure the above documentation comment is correct
  // TODO: ensure this will always return the mnemonic. If not, this function should throw an exception
  //Function is used in _getMnemonicList()
  // wrap in mutex? -> would need to be Future<String>
  static String getMnemonic() {
    try {
      String mnemonic = lib_mwc.walletMnemonic();
      if (mnemonic.isEmpty) {
        throw Exception("Error getting mnemonic, returned empty string");
      }
      return mnemonic;
    } catch (e) {
      throw Exception(e.toString());
    }
  }

  static Future<String> _initLogs(
    ({
      String config,
    }) data,
  ) async {
    try {
      final String mnemonic = lib_mwc.initLogs(data.config);
      if (mnemonic.isEmpty) {
        throw Exception("Error getting mnemonic, returned empty string");
      }
      return mnemonic;
    } catch (e) {
      throw Exception(e.toString());
    }
  }

  static Future<String> initLogs({
    required String config,
  }) async {
    return await m.protect(() async {
      try {
        return await compute(
          _initLogs,
          (config: config,),
        );
      } catch (e) {
        throw ("Error init logs : ${e.toString()}");
      }
    });
  }

  // Private function wrapper for compute
  static Future<String> _initializeWalletWrapper(
    ({
      String config,
      String mnemonic,
      String password,
      String name,
    }) data,
  ) async {
    final String initWalletStr = lib_mwc.initWallet(
      data.config,
      data.mnemonic,
      data.password,
      data.name,
    );
    return initWalletStr;
  }

  ///
  /// Create a new mwc wallet.
  ///
  // TODO: Complete/modify the documentation comment above
  // TODO: Should return a void future. On error this function should throw and exception
  static Future<String> initializeNewWallet({
    required String config,
    required String mnemonic,
    required String password,
    required String name,
  }) async {
    return await m.protect(() async {
      try {
        return await compute(
          _initializeWalletWrapper,
          (
            config: config,
            mnemonic: mnemonic,
            password: password,
            name: name,
          ),
        );
      } catch (e) {
        throw ("Error creating new wallet : ${e.toString()}");
      }
    });
  }

  ///
  /// Private function wrapper for wallet balances
  ///
  static Future<String> _walletBalancesWrapper(
    ({String wallet, int refreshFromNode, int minimumConfirmations}) data,
  ) async {
    return lib_mwc.getWalletInfo(
        data.wallet, data.refreshFromNode, data.minimumConfirmations);
  }

  ///
  /// Get balance information for the currently open wallet
  ///
  static Future<
          ({
            double awaitingFinalization,
            double pending,
            double spendable,
            double total
          })>
      getWalletBalances(
          {required String wallet,
          required int refreshFromNode,
          required int minimumConfirmations}) async {
    return await m.protect(() async {
      try {
        String balances = await compute(_walletBalancesWrapper, (
          wallet: wallet,
          refreshFromNode: refreshFromNode,
          minimumConfirmations: minimumConfirmations,
        ));

        //If balances is valid json return, else return error
        if (isMwcNativeError(balances)) {
          throw Exception(balances);
        }
        var jsonBalances = json.decode(balances);
        //Return balances as record
        ({
          double spendable,
          double pending,
          double total,
          double awaitingFinalization
        }) balancesRecord = (
          spendable: jsonBalances['amount_currently_spendable'],
          pending: jsonBalances['amount_awaiting_finalization'],
          total: jsonBalances['total'],
          awaitingFinalization: jsonBalances['amount_awaiting_finalization'],
        );
        return balancesRecord;
      } catch (e) {
        throw ("Error getting wallet info : ${e.toString()}");
      }
    });
  }

  ///
  /// Private function wrapper for scanning output function
  ///
  static Future<String> _scanOutputsWrapper(
    ({String wallet, int startHeight, int numberOfBlocks}) data,
  ) async {
    return lib_mwc.scanOutPuts(
      data.wallet,
      data.startHeight,
      data.numberOfBlocks,
    );
  }

  ///
  /// Scan MWC outputs
  ///
  static Future<int> scanOutputs({
    required String wallet,
    required int startHeight,
    required int numberOfBlocks,
  }) async {
    try {
      final result = await m.protect(() async {
        return await compute(
          _scanOutputsWrapper,
          (
            wallet: wallet,
            startHeight: startHeight,
            numberOfBlocks: numberOfBlocks,
          ),
        );
      });
      final response = int.tryParse(result);
      if (response == null) {
        throw Exception(result);
      }
      return response;
    } catch (e) {
      throw ("Libmwc.scanOutputs failed: ${e.toString()}");
    }
  }

  ///
  /// Private function wrapper for create transactions
  ///
  static Future<String> _createTransactionWrapper(
    ({
      String wallet,
      int amount,
      String address,
      int secretKeyIndex,
      String mwcmqsConfig,
      int minimumConfirmations,
      String note,
    }) data,
  ) async {
    return lib_mwc.createTransaction(
        data.wallet,
        data.amount,
        data.address,
        data.secretKeyIndex,
        data.mwcmqsConfig,
        data.minimumConfirmations,
        data.note);
  }

  ///
  /// Create an MWC transaction
  ///
  static Future<({String slateId, String commitId})> createTransaction({
    required String wallet,
    required int amount,
    required String address,
    required int secretKeyIndex,
    required String mwcmqsConfig,
    required int minimumConfirmations,
    required String note,
  }) async {
    return await m.protect(() async {
      try {
        String result = await compute(_createTransactionWrapper, (
          wallet: wallet,
          amount: amount,
          address: address,
          secretKeyIndex: secretKeyIndex,
          mwcmqsConfig: mwcmqsConfig,
          minimumConfirmations: minimumConfirmations,
          note: note,
        ));

        if (isMwcNativeError(result)) {
          throw Exception("Error creating transaction ${result.toString()}");
        }

        //Decode sent tx and return Slate Id
        final slate0 = jsonDecode(result);
        final slate = jsonDecode(slate0[0] as String);
        final part1 = jsonDecode(slate[0] as String);
        final part2 = jsonDecode(slate[1] as String);

        List<dynamic>? outputs = part2['tx']?['body']?['outputs'] as List;
        String? commitId =
            (outputs.isEmpty) ? '' : outputs[0]['commit'] as String;

        ({String slateId, String commitId}) data = (
          slateId: part1[0]['tx_slate_id'],
          commitId: commitId,
        );

        return data;
      } catch (e) {
        throw ("Error creating mwc transaction : ${e.toString()}");
      }
    });
  }

  ///
  /// Private function wrapper for get transactions
  ///
  static Future<String> _getTransactionsWrapper(
    ({
      String wallet,
      int refreshFromNode,
    }) data,
  ) async {
    return lib_mwc.getTransactions(
      data.wallet,
      data.refreshFromNode,
    );
  }

  ///
  ///
  ///
  static Future<List<Transaction>> getTransactions({
    required String wallet,
    required int refreshFromNode,
  }) async {
    return await m.protect(() async {
      try {
        var result = await compute(_getTransactionsWrapper, (
          wallet: wallet,
          refreshFromNode: refreshFromNode,
        ));

        if (isMwcNativeError(result)) {
          throw Exception(
              "Error getting mwc transactions ${result.toString()}");
        }

//Parse the returned data as an mwcTransaction
        List<Transaction> finalResult = [];
        var jsonResult = json.decode(result) as List;

        for (var tx in jsonResult) {
          Transaction itemTx = Transaction.fromJson(tx);
          finalResult.add(itemTx);
        }
        return finalResult;
      } catch (e) {
        throw ("Error getting mwc transactions : ${e.toString()}");
      }
    });
  }

  ///
  /// Private function for cancel transaction function
  ///
  static Future<String> _cancelTransactionWrapper(
    ({
      String wallet,
      String transactionId,
    }) data,
  ) async {
    return lib_mwc.cancelTransaction(
      data.wallet,
      data.transactionId,
    );
  }

  ///
  /// Cancel current mwc transaction
  ///
  /// returns an empty String on success, error message on failure
  static Future<String> cancelTransaction({
    required String wallet,
    required String transactionId,
  }) async {
    return await m.protect(() async {
      try {
        return await compute(_cancelTransactionWrapper, (
          wallet: wallet,
          transactionId: transactionId,
        ));
      } catch (e) {
        throw ("Error canceling mwc transaction : ${e.toString()}");
      }
    });
  }

  static Future<int> _chainHeightWrapper(
    ({
      String config,
    }) data,
  ) async {
    return lib_mwc.getChainHeight(data.config);
  }

  static Future<int> getChainHeight({
    required String config,
  }) async {
    return await m.protect(() async {
      try {
        return await compute(_chainHeightWrapper, (config: config,));
      } catch (e) {
        throw ("Error getting chain height : ${e.toString()}");
      }
    });
  }

  ///
  /// Private function for address info function
  ///
  static Future<String> _addressInfoWrapper(
    ({String wallet, int index}) data,
  ) async {
    return lib_mwc.getAddressInfo(
      data.wallet,
      data.index,
    );
  }

  ///
  /// get mwc address info
  ///
  static Future<String> getAddressInfo({
    required String wallet,
    required int index,
  }) async {
    return await m.protect(() async {
      try {
        return await compute(
            _addressInfoWrapper, (wallet: wallet, index: index));
      } catch (e) {
        throw ("Error getting address info : ${e.toString()}");
      }
    });
  }

  ///
  /// Private function for getting transaction fees
  ///
  static Future<String> _transactionFeesWrapper(
    ({
      String wallet,
      int amount,
      int minimumConfirmations,
    }) data,
  ) async {
    return lib_mwc.getTransactionFees(
      data.wallet,
      data.amount,
      data.minimumConfirmations,
    );
  }

  ///
  /// get transaction fees for mwc
  ///
  static Future<({int fee, bool strategyUseAll, int total})>
      getTransactionFees({
    required String wallet,
    required int amount,
    required int minimumConfirmations,
    required int available,
  }) async {
    return await m.protect(() async {
      try {
        String fees = await compute(_transactionFeesWrapper, (
          wallet: wallet,
          amount: amount,
          minimumConfirmations: minimumConfirmations,
        ));

        if (available == amount) {
          if (fees.contains("Required")) {
            var splits = fees.split(" ");
            Decimal required = Decimal.zero;
            Decimal available = Decimal.zero;
            for (int i = 0; i < splits.length; i++) {
              var word = splits[i];
              if (word == "Required:") {
                required = Decimal.parse(
                    splits[i + 1].replaceAll(",", "").replaceAll("\"", ""));
              } else if (word == "Available:") {
                available = Decimal.parse(
                    splits[i + 1].replaceAll(",", "").replaceAll("\"", ""));
              }
            }
            int largestSatoshiFee =
                ((required - available) * Decimal.fromInt(1000000000))
                    .toBigInt()
                    .toInt();
            var amountSending = amount - largestSatoshiFee;
            //Get fees for this new amount
            fees = await compute(_transactionFeesWrapper, (
              wallet: wallet,
              amount: amountSending,
              minimumConfirmations: minimumConfirmations,
            ));
          }
        }

        if (isMwcNativeError(fees)) {
          //Check if the error is an
          //Throw the returned error
          throw Exception(fees);
        }
        var decodedFees = json.decode(fees);
        var feeItem = decodedFees[0];
        ({
          bool strategyUseAll,
          int total,
          int fee,
        }) feeRecord = (
          strategyUseAll: feeItem['selection_strategy_is_use_all'],
          total: feeItem['total'],
          fee: feeItem['fee'],
        );
        return feeRecord;
      } catch (e) {
        throw (e.toString());
      }
    });
  }

  ///
  /// Private function wrapper for recover wallet function
  ///
  static Future<String> _recoverWalletWrapper(
    ({
      String config,
      String password,
      String mnemonic,
      String name,
    }) data,
  ) async {
    return lib_mwc.recoverWallet(
      data.config,
      data.password,
      data.mnemonic,
      data.name,
    );
  }

  ///
  /// Recover an mwc wallet using a mnemonic
  ///
  static Future<void> recoverWallet(
      {required String config,
      required String password,
      required String mnemonic,
      required String name}) async {
    try {
      await compute(_recoverWalletWrapper, (
        config: config,
        password: password,
        mnemonic: mnemonic,
        name: name,
      ));
    } catch (e) {
      throw (e.toString());
    }
  }

  ///
  /// Private function wrapper for delete wallet function
  ///
  static Future<String> _deleteWalletWrapper(
    ({
      String wallet,
      String config,
    }) data,
  ) async {
    return lib_mwc.deleteWallet(
      data.wallet,
      data.config,
    );
  }

  ///
  /// Delete an mwc wallet
  ///
  static Future<String> deleteWallet({
    required String wallet,
    required String config,
  }) async {
    try {
      return await compute(_deleteWalletWrapper, (
        wallet: wallet,
        config: config,
      ));
    } catch (e) {
      throw ("Error deleting wallet : ${e.toString()}");
    }
  }

  ///
  /// Private function wrapper for open wallet function
  ///
  static String _openWalletWrapper(
    ({
      String config,
      String password,
    }) data,
  ) {
    return lib_mwc.openWallet(
      data.config,
      data.password,
    );
  }

  ///
  /// Open an mwc wallet
  ///
  static Future<String> openWallet({
    required String config,
    required String password,
  }) {
    return compute(_openWalletWrapper, (
      config: config,
      password: password,
    ));
  }

  ///
  /// Private function for txHttpSend function
  ///
  static Future<String> _txHttpSendWrapper(
    ({
      String wallet,
      int selectionStrategyIsAll,
      int minimumConfirmations,
      String message,
      int amount,
      String address,
    }) data,
  ) async {
    return lib_mwc.txHttpSend(
      data.wallet,
      data.selectionStrategyIsAll,
      data.minimumConfirmations,
      data.message,
      data.amount,
      data.address,
    );
  }

  ///
  ///
  ///
  static Future<({String commitId, String slateId})> txHttpSend({
    required String wallet,
    required int selectionStrategyIsAll,
    required int minimumConfirmations,
    required String message,
    required int amount,
    required String address,
  }) async {
    try {
      var result = await compute(_txHttpSendWrapper, (
        wallet: wallet,
        selectionStrategyIsAll: selectionStrategyIsAll,
        minimumConfirmations: minimumConfirmations,
        message: message,
        amount: amount,
        address: address,
      ));
      if (isMwcNativeError(result)) {
        throw Exception("Error creating transaction ${result.toString()}");
      }

      //Decode sent tx and return Slate Id
      final slate0 = jsonDecode(result);
      final slate = jsonDecode(slate0[0] as String);
      final part1 = jsonDecode(slate[0] as String);
      final part2 = jsonDecode(slate[1] as String);

      ({String slateId, String commitId}) data = (
        slateId: part1[0]['tx_slate_id'],
        commitId: part2['tx']['body']['outputs'][0]['commit'],
      );

      return data;
    } catch (e) {
      throw ("Error sending tx HTTP : ${e.toString()}");
    }
  }

  static String _txReceiveWrapper(
    ({String wallet, String slateJson}) data,
  ) => lib_mwc.txReceive(data.wallet, data.slateJson);

  static String _txFinalizeWrapper(
    ({String wallet, String slateJson}) data,
  ) => lib_mwc.txFinalize(data.wallet, data.slateJson);

  static Future<String> _txInitWrapper(
    ({
      String wallet,
      int selectionStrategyIsAll,
      int minimumConfirmations,
      String message,
      int amount,
    }) data,
  ) => lib_mwc.txInit(
    data.wallet,
    data.selectionStrategyIsAll,
    data.minimumConfirmations,
    data.message,
    data.amount,
  );

  static Future<String> _encodeSlatepackWrapper(
    ({String slateJson, String recipientAddress}) data,
  ) => lib_mwc.encodeSlatepack(data.slateJson, data.recipientAddress);

  static Future<String> _encodeSlatepackEnhancedWrapper(
    ({String wallet, String slateJson, String recipientAddress}) data,
  ) => lib_mwc.encodeSlatepackEnhanced(
    data.wallet,
    data.slateJson,
    data.recipientAddress,
  );

  static Future<String> _decodeSlatepackWrapper(String slatepack) =>
      lib_mwc.decodeSlatepack(slatepack);

  static Future<String> _decodeSlatepackEnhancedWrapper(
    ({String wallet, String slatepack}) data,
  ) => lib_mwc.decodeSlatepackEnhanced(data.wallet, data.slatepack);

  // Listener start and stop are serialized with each other, not with [m]:
  // a stop can wait on the relay, and wallet calls must not queue behind it.
  static final Mutex _listenerMutex = Mutex();

  @visibleForTesting
  static MwcMqsListenerNative listenerNative = const MwcMqsListenerNative();

  static final Stopwatch _listenerStopwatch = Stopwatch()..start();

  /// Monotonic time for listener timing.
  @visibleForTesting
  static Duration Function() listenerElapsed = () => _listenerStopwatch.elapsed;

  /// How long a start waits for the native worker to begin running.
  @visibleForTesting
  static Duration listenerStartTimeout = const Duration(seconds: 10);

  /// How long the worker must stay running before a start reports success.
  /// A relay whose name does not resolve, that refuses the connection or
  /// that fails TLS ends the worker within this. A relay that does not answer
  /// at all is only noticed by a later start, once the worker has ended.
  @visibleForTesting
  static Duration listenerStartSettle = const Duration(seconds: 2);

  @visibleForTesting
  static Duration listenerPollInterval = const Duration(milliseconds: 100);

  /// How long the preferred wallet keeps priority while it has no running
  /// listener. Every start, health check or stop it makes renews this, so a
  /// recovering wallet keeps it, and a handle nobody uses any more loses it.
  @visibleForTesting
  static Duration preferredWalletGrace = const Duration(minutes: 5);

  /// Starts the MWCMQS listener for [wallet], or keeps the one running.
  ///
  /// Only one listener runs per process. [allowTakeover] is for the wallet
  /// the user is looking at: it replaces another wallet's listener and, once
  /// its own listener runs, makes [wallet] the preferred wallet. Without it, a
  /// start never replaces another wallet's running listener and defers to the
  /// preferred wallet while that wallet keeps priority. A listener this
  /// isolate did not start, such as one left running across a hot restart,
  /// is replaced by any start.
  ///
  /// [MwcMqsListenerStartResult.started] means the native worker is running. The
  /// relay can still fail later; calling this again replaces a listener that
  /// has stopped. Throws when the listener cannot be started, with the native
  /// error when there is one.
  static Future<MwcMqsListenerStartResult> startMwcMqsListener({
    required String wallet,
    required String mwcmqsConfig,
    bool allowTakeover = false,
  }) {
    return _listenerMutex.protect(() async {
      try {
        return await _startMwcMqsListener(
          wallet: wallet,
          mwcmqsConfig: mwcmqsConfig,
          allowTakeover: allowTakeover,
        );
      } catch (e) {
        throw ("Error starting wallet listener ${e.toString()}");
      }
    });
  }

  static Future<MwcMqsListenerStartResult> _startMwcMqsListener({
    required String wallet,
    required String mwcmqsConfig,
    required bool allowTakeover,
  }) async {
    final native = listenerNative;
    if (ListenerManager.preferredWallet == wallet) {
      ListenerManager.preferredWalletSeen = listenerElapsed();
    }
    _adoptLeftoverMwcMqsListener();

    final current = ListenerManager.pointer;
    final currentRunning = current != null &&
        native.status(current.address) == MwcMqsListenerStatus.running;
    if (currentRunning && ListenerManager.wallet == wallet) {
      if (allowTakeover) _preferWallet(wallet);
      return MwcMqsListenerStartResult.reused;
    }
    if (!allowTakeover) {
      // A listener no wallet here started is always replaced.
      if (currentRunning && ListenerManager.wallet != null) {
        return MwcMqsListenerStartResult.keptOtherWallet;
      }
      if (_preferredWalletHasPriority(over: wallet)) {
        return MwcMqsListenerStartResult.deferredToPreferredWallet;
      }
    }

    if (current != null) {
      final previous = await _stopCurrentMwcMqsListener();
      if (!previous.stopped) {
        // The other wallet's listener has been told to stop. Keep the slot
        // for this wallet so that wallet's health check cannot reclaim it
        // while this wallet's own checks retry.
        if (allowTakeover) _preferWallet(wallet);
        throw StateError(
          'The previous MWCMQS listener is still stopping; try again later',
        );
      }
    }

    final address = native.start(wallet, mwcmqsConfig);
    if (address == 0) {
      throw StateError(
        'The MWCMQS listener could not be started: another listener is '
        'registered, or its threads could not be created',
      );
    }
    // Registered before it is known to run, so a listener that cannot be
    // released yet is still stopped by the next start or stop.
    ListenerManager.pointer = Pointer<Void>.fromAddress(address);
    ListenerManager.wallet = wallet;

    final failure = await _waitForMwcMqsListener(address);
    if (failure != null) {
      final result = await _stopCurrentMwcMqsListener();
      throw StateError(result.error ?? failure);
    }
    if (allowTakeover) _preferWallet(wallet);
    return MwcMqsListenerStartResult.started;
  }

  /// Returns null once the worker has run for [listenerStartSettle], or why
  /// it is not running.
  static Future<String?> _waitForMwcMqsListener(int address) async {
    final deadline = listenerElapsed() + listenerStartTimeout;
    Duration? runningSince;
    while (true) {
      final status = listenerNative.status(address);
      final now = listenerElapsed();
      if (status == MwcMqsListenerStatus.exited) {
        return 'MWCMQS listener stopped while starting';
      }
      if (status == MwcMqsListenerStatus.running) {
        runningSince ??= now;
        if (now - runningSince >= listenerStartSettle) return null;
      } else {
        runningSince = null;
      }
      if (runningSince == null && now >= deadline) {
        return 'MWCMQS listener did not start within '
            '${listenerStartTimeout.inSeconds} s';
      }
      await Future<void>.delayed(listenerPollInterval);
    }
  }

  /// Stops the registered listener. It stays registered until the native
  /// side has released it.
  static Future<({bool stopped, String? error})>
      _stopCurrentMwcMqsListener() async {
    final result = await listenerNative.stop(ListenerManager.pointer!.address);
    if (result.stopped) {
      ListenerManager.pointer = null;
      ListenerManager.wallet = null;
      if (result.error != null) ListenerManager.lastExitError = result.error;
    }
    return result;
  }

  /// Picks up a listener this isolate did not start: Dart state is lost on a
  /// hot restart or a new Flutter engine, while the native listener lives on.
  static void _adoptLeftoverMwcMqsListener() {
    if (ListenerManager.pointer != null) return;
    final leftover = listenerNative.current();
    if (leftover == 0) return;
    ListenerManager.pointer = Pointer<Void>.fromAddress(leftover);
    ListenerManager.wallet = null;
  }

  static void _preferWallet(String wallet) {
    ListenerManager.preferredWallet = wallet;
    ListenerManager.preferredWalletSeen = listenerElapsed();
  }

  static bool _preferredWalletHasPriority({required String over}) {
    final preferred = ListenerManager.preferredWallet;
    final seen = ListenerManager.preferredWalletSeen;
    return preferred != null &&
        preferred != over &&
        seen != null &&
        listenerElapsed() - seen < preferredWalletGrace;
  }

  /// Stops [wallet]'s listener. Returns true once it has stopped, and false
  /// when [wallet] has no listener or its listener is still stopping; a
  /// listener that is still stopping stays registered, and [wallet]'s next
  /// stop, or a start that needs the slot, finishes stopping it.
  ///
  /// [releasePreference] gives up [wallet]'s priority, for a wallet that is
  /// being closed.
  static Future<bool> stopMwcMqsListener({
    required String wallet,
    bool releasePreference = false,
  }) {
    return _listenerMutex.protect(() async {
      if (ListenerManager.preferredWallet == wallet) {
        if (releasePreference) {
          ListenerManager.preferredWallet = null;
          ListenerManager.preferredWalletSeen = null;
        } else {
          ListenerManager.preferredWalletSeen = listenerElapsed();
        }
      }
      if (!ListenerManager.owns(wallet)) return false;
      return (await _stopCurrentMwcMqsListener()).stopped;
    });
  }

  /// Receive a transaction slate (step 2 of slatepack flow).
  static Future<({String slateId, String commitId})> txReceive({
    required String wallet,
    required String slateJson,
  }) async {
    return await m.protect(() async {
      try {
        final result = await compute(
          _txReceiveWrapper,
          (wallet: wallet, slateJson: slateJson),
        );
        if (isMwcNativeError(result)) {
          throw Exception("Error receiving transaction $result");
        }

        // Robustly extract the updated slate JSON from the nested tuple.
        final outer = jsonDecode(result);
        if (outer is! List || outer.isEmpty) {
          throw Exception('Unexpected receive result shape');
        }
        final first = outer[0];
        if (first == null || first is! String) {
          throw Exception('Unexpected receive tuple inner type');
        }
        final inner = jsonDecode(first);
        if (inner is! List || inner.length < 2 || inner[1] == null || inner[1] is! String) {
          throw Exception('Unexpected receive inner pair shape');
        }
        final updatedSlateJson = inner[1] as String;
        final updatedSlate = jsonDecode(updatedSlateJson);

        final List<dynamic> outputs =
            updatedSlate['tx']?['body']?['outputs'] as List? ?? [];
        final commitId =
            outputs.isEmpty ? '' : (outputs[0]['commit'] as String? ?? '');

        final ({String slateId, String commitId}) data = (
          slateId: (updatedSlate['id'] as String? ?? ''),
          commitId: commitId,
        );

        return data;
      } catch (e) {
        throw ("Error receiving transaction: ${e.toString()}");
      }
    });
  }

  /// Receive a transaction slate and return updated slate JSON for re-encoding.
  static Future<({String slateId, String commitId, String slateJson})>
      txReceiveDetailed({
    required String wallet,
    required String slateJson,
  }) async {
    return await m.protect(() async {
      try {
        final result = await compute(
          _txReceiveWrapper,
          (wallet: wallet, slateJson: slateJson),
        );
        if (isMwcNativeError(result)) {
          throw Exception("Error receiving transaction $result");
        }

        // Current Rust returns outer tuple: ( json_pair, {"slate_msg":""} )
        // where json_pair is a JSON-encoded array: [ txs_json, updated_slate_json ]
        final outer = jsonDecode(result);
        final jsonPairEncoded = outer[0] as String;
        final pair = jsonDecode(jsonPairEncoded);
        // Extract updated slate JSON (second element)
        final updatedSlateJson = pair[1] as String;
        // Parse to fetch ids for convenience from the updated slate
        final updatedSlate = jsonDecode(updatedSlateJson);

        final List<dynamic> outputs =
            updatedSlate['tx']?['body']?['outputs'] as List? ?? [];
        final commitId =
            outputs.isEmpty ? '' : (outputs[0]['commit'] as String? ?? '');

        final ({String slateId, String commitId, String slateJson}) data = (
          slateId: (updatedSlate['id'] as String? ?? ''),
          commitId: commitId,
          slateJson: updatedSlateJson,
        );

        return data;
      } catch (e) {
        throw ("Error receiving transaction: ${e.toString()}");
      }
    });
  }

  /// Finalize a transaction slate (step 3 of slatepack flow).
  static Future<({String slateId, String commitId, bool posted})> txFinalize({
    required String wallet,
    required String slateJson,
  }) async {
    return await m.protect(() async {
      try {
        final result = await compute(
          _txFinalizeWrapper,
          (wallet: wallet, slateJson: slateJson),
        );
        if (isMwcNativeError(result)) {
          throw Exception("Error finalizing transaction $result");
        }

        // Decode the finalized tx and return Slate Id and CommitId.
        final slate0 = jsonDecode(result);
        final slate = jsonDecode(slate0[0] as String);
        final part1 = jsonDecode(slate[0] as String);
        final part2 = jsonDecode(slate[1] as String);

        final List<dynamic> outputs =
            part2['tx']?['body']?['outputs'] as List? ?? [];
        final commitId =
            outputs.isEmpty ? '' : (outputs[0]['commit'] as String? ?? '');

        final ({String slateId, String commitId, bool posted}) data = (
          slateId: part1[0]['tx_slate_id'],
          commitId: commitId,
          posted: parseMwcFinalizePosted(result),
        );

        return data;
      } catch (e) {
        throw ("Error finalizing transaction: ${e.toString()}");
      }
    });
  }

  // ==================================================================
  // SLATEPACK METHODS
  // ==================================================================

  /// Initialize a send (S1) without finalization/posting and return the slate JSON.
  static Future<String> txInit({
    required String wallet,
    required int amount,
    int minimumConfirmations = 1,
    bool selectionStrategyIsAll = false,
    String message = '',
  }) async {
    return await m.protect(() async {
      final result = await compute(
        _txInitWrapper,
        (
          wallet: wallet,
          selectionStrategyIsAll: selectionStrategyIsAll ? 1 : 0,
          minimumConfirmations: minimumConfirmations,
          message: message,
          amount: amount,
        ),
      );
      if (isMwcNativeError(result)) {
        throw Exception('Error initializing slate: $result');
      }
      return result; // This is the raw Slate JSON (S1)
    });
  }

  ///
  /// Encode slate as slatepack with optional encryption.
  ///
  /// Parameters:
  /// - slateJson: The slate data in JSON format.
  /// - recipientAddress: Optional recipient address for encryption.
  /// - encrypt: Whether to encrypt the slatepack (requires recipientAddress and wallet).
  /// - wallet: Optional wallet handle for encryption context.
  ///
  /// Returns a record with the slatepack string, encryption status, and recipient address.
  ///
  static Future<
          ({String slatepack, bool wasEncrypted, String? recipientAddress})>
      encodeSlatepack({
    required String slateJson,
    String? recipientAddress,
    bool encrypt = false,
    String? wallet,
  }) async {
    try {
      // If consumer accidentally passes the (txs_json, slate_json) tuple-as-JSON,
      // unwrap it to the actual slate JSON (second element) to prevent malformed S2s.
      try {
        final dynamic maybe = jsonDecode(slateJson);
        if (maybe is List &&
            maybe.length == 2 &&
            maybe[0] is String &&
            maybe[1] is String) {
          final dynamic trySlate = jsonDecode(maybe[1] as String);
          if (trySlate is Map || trySlate is List) {
            slateJson = maybe[1] as String;
          }
        }
      } catch (_) {
        // Not a tuple or not JSON; proceed as-is.
      }

      String slatepackResult;

      // Prefer wallet-aware encoding whenever wallet is provided so the sender key
      // is included even for unencrypted slatepacks (improves compatibility).
      if (wallet != null) {
        slatepackResult = await m.protect(
          () => compute(
            _encodeSlatepackEnhancedWrapper,
            (
              wallet: wallet,
              slateJson: slateJson,
              recipientAddress: recipientAddress ?? '',
            ),
          ),
        );
      } else {
        // Fallback to basic function (no wallet context).
        slatepackResult = await compute(
          _encodeSlatepackWrapper,
          (
            slateJson: slateJson,
            recipientAddress: recipientAddress ?? '',
          ),
        );
      }

      if (isMwcNativeError(slatepackResult)) {
        // Do not produce local Base58 armor for interoperability; surface the error.
        throw Exception("Error encoding slatepack: $slatepackResult");
      }

      // Ensure canonical newline formatting for compatibility with MWCQT and others.
      final canon = canonicalizeSlatepackArmor(slatepackResult);

      return (
        slatepack: canon,
        wasEncrypted: encrypt && recipientAddress != null,
        recipientAddress: encrypt ? recipientAddress : null,
      );
    } catch (e) {
      // Surface the error directly; other wallets cannot decode local fallback armor.
      throw ("Error encoding slatepack: ${e.toString()}");
    }
  }

  ///
  /// Decode slatepack with automatic encryption detection.
  ///
  /// Parameters:
  /// - slatepack: The slatepack string to decode.
  ///
  /// Returns a record with the decoded slate JSON, encryption status, and addresses.
  ///
  static Future<
      ({
        String slateJson,
        bool wasEncrypted,
        String? senderAddress,
        String? recipientAddress,
      })> decodeSlatepack({
    required String slatepack,
  }) async {
    try {
      final decodeResult = await compute(_decodeSlatepackWrapper, slatepack);

      if (isMwcDecodeFailure(decodeResult)) {
        // Fallback: decode locally-armored unencrypted slatepack.
        final local = _dearmorSlatepackLocally(slatepack);
        return (
          slateJson: local,
          wasEncrypted: false,
          senderAddress: null,
          recipientAddress: null,
        );
      }

      final decodeResponse = jsonDecode(decodeResult);

      final wasEncrypted = decodeResponse['sender'] != null ||
          decodeResponse['recipient'] != null;

      return (
        slateJson: decodeResponse['slate_json'] as String,
        wasEncrypted: wasEncrypted,
        senderAddress: decodeResponse['sender'] as String?,
        recipientAddress: decodeResponse['recipient'] as String?,
      );
    } catch (e) {
      // Fallback: decode locally-armored unencrypted slatepack.
      try {
        final local = _dearmorSlatepackLocally(slatepack);
        return (
          slateJson: local,
          wasEncrypted: false,
          senderAddress: null,
          recipientAddress: null,
        );
      } catch (e2) {
        throw ("Error decoding slatepack: ${e.toString()}");
      }
    }
  }

  /// Build a proper S2 slatepack from an incoming S1 slatepack.
  /// - Automatically decrypts S1 if unencrypted, or if encrypted and wallet is available.
  /// - Calls txReceive to update the slate.
  /// - Re-encodes S2, preserving encryption by targeting the original sender when possible.
  static Future<String> buildResponseSlatepack({
    required String wallet,
    required String slatepackS1,
  }) async {
    // Decode S1 (use wallet-aware path for encrypted slatepacks)
    final decoded =
        await decodeSlatepackWithWallet(wallet: wallet, slatepack: slatepackS1);

    // Update slate (receive)
    final received = await txReceiveDetailed(
      wallet: wallet,
      slateJson: decoded.slateJson,
    );

    // If S1 was encrypted and we know the sender, encrypt S2 back to sender
    final bool shouldEncrypt =
        decoded.wasEncrypted && decoded.senderAddress != null;
    final enc = await encodeSlatepack(
      slateJson: received.slateJson,
      recipientAddress: decoded.senderAddress,
      encrypt: shouldEncrypt,
      wallet: shouldEncrypt ? wallet : null,
    );
    return enc.slatepack;
  }

  /// Decode slatepack using wallet context (supports encrypted slatepacks).
  static Future<
      ({
        String slateJson,
        bool wasEncrypted,
        String? senderAddress,
        String? recipientAddress,
      })> decodeSlatepackWithWallet({
    required String wallet,
    required String slatepack,
  }) async {
    try {
      final decodeResult = await m.protect(
        () => compute(
          _decodeSlatepackEnhancedWrapper,
          (wallet: wallet, slatepack: slatepack),
        ),
      );

      if (isMwcDecodeFailure(decodeResult)) {
        // Fallback to basic decode which may handle unencrypted local armor
        return await decodeSlatepack(slatepack: slatepack);
      }

      final decodeResponse = jsonDecode(decodeResult);
      final wasEncrypted = decodeResponse['sender'] != null ||
          decodeResponse['recipient'] != null;

      return (
        slateJson: decodeResponse['slate_json'] as String,
        wasEncrypted: wasEncrypted,
        senderAddress: decodeResponse['sender'] as String?,
        recipientAddress: decodeResponse['recipient'] as String?,
      );
    } catch (e) {
      // Fallback to basic decode
      return await decodeSlatepack(slatepack: slatepack);
    }
  }

  ///
  /// Check if a slatepack is encrypted.
  ///
  static Future<bool> isSlatepackEncrypted(String slatepack) async {
    try {
      final decodeResult = await decodeSlatepack(slatepack: slatepack);
      return decodeResult.wasEncrypted;
    } catch (e) {
      // If we can't decode it at all, assume it might be encrypted
      // and we don't have the right keys.
      return true;
    }
  }

  // ==========================
  // Local slatepack armor (fallback for tests)
  // ==========================

  static const _beginMarker = 'BEGINSLATEPACK.';
  static const _endMarker = 'ENDSLATEPACK.';
  static const _sep = ' ';

  /// Normalize/canonicalize a slatepack string's armor whitespace.
  /// - Ensures a newline after the begin marker and before the end marker.
  /// - Preserves the payload as-is (does not mutate groups or characters).
  static String canonicalizeSlatepackArmor(String slatepack) {
    final s = slatepack.trim();
    final beginIdx = s.indexOf(_beginMarker);
    final endIdx = s.lastIndexOf(_endMarker);
    if (beginIdx < 0 || endIdx < 0 || endIdx <= beginIdx) return slatepack;

    final before = s.substring(0, beginIdx + _beginMarker.length);
    final middleRaw = s.substring(beginIdx + _beginMarker.length, endIdx);
    final after = s.substring(endIdx);

    // Normalize payload: strip whitespace and reflow to fixed-width lines for compatibility.
    final payload = middleRaw.replaceAll(RegExp(r"\s+"), "").trim();
    const lineLen = 60;
    final lines = <String>[];
    for (int i = 0; i < payload.length; i += lineLen) {
      final end = (i + lineLen < payload.length) ? i + lineLen : payload.length;
      lines.add(payload.substring(i, end));
    }

    final sb = StringBuffer();
    sb.write(before);
    sb.write('\n');
    sb.writeAll(lines, '\n');
    sb.write('\n');
    sb.write(after);
    return sb.toString();
  }

  static String _armorSlateJsonLocally(String slateJson) {
    final payload = _base58Encode(slateJson.codeUnits);
    return '$_beginMarker$_sep$payload$_sep$_endMarker';
  }

  static String _dearmorSlatepackLocally(String slatepack) {
    final s = slatepack.trim();
    final beginIdx = s.indexOf(_beginMarker);
    final endIdx = s.lastIndexOf(_endMarker);
    if (beginIdx < 0 || endIdx < 0 || endIdx <= beginIdx) {
      throw Exception('Invalid slatepack armor');
    }
    final inner = s
        .substring(beginIdx + _beginMarker.length, endIdx)
        .trim()
        .replaceAll('\n', ' ')
        .trim();
    // Remove trailing/leading separators and spaces.
    final content = inner
        .trim()
        .trimLeft()
        .trimRight()
        .replaceAll(RegExp(r'\s+'), ' ')
        .trim();
    final decoded = _base58Decode(content
        .replaceAll(' .', '')
        .replaceAll('. ', '')
        .replaceAll(' . ', ' ')
        .trim());
    return String.fromCharCodes(decoded);
  }

  // Minimal Base58 encoding/decoding (Bitcoin alphabet)
  static const String _alphabet =
      '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
  static final Map<int, int> _alphabetIndex = {
    for (int i = 0; i < _alphabet.length; i++) _alphabet.codeUnitAt(i): i
  };

  static String _base58Encode(List<int> bytes) {
    if (bytes.isEmpty) return '';
    int zeros = 0;
    while (zeros < bytes.length && bytes[zeros] == 0) {
      zeros++;
    }
    final List<int> input = List<int>.from(bytes);
    final List<int> encoded = [];
    int start = zeros;
    while (start < input.length) {
      int carry = 0;
      for (int i = start; i < input.length; i++) {
        int x = (input[i] & 0xff) + (carry << 8);
        input[i] = x ~/ 58;
        carry = x % 58;
      }
      encoded.add(carry);
      while (start < input.length && input[start] == 0) {
        start++;
      }
    }
    final StringBuffer sb = StringBuffer();
    for (int i = 0; i < zeros; i++) {
      sb.write('1');
    }
    for (int i = encoded.length - 1; i >= 0; i--) {
      sb.write(_alphabet[encoded[i]]);
    }
    return sb.toString();
  }

  static List<int> _base58Decode(String s) {
    if (s.isEmpty) return <int>[];
    int zeros = 0;
    while (zeros < s.length && s.codeUnitAt(zeros) == '1'.codeUnitAt(0)) {
      zeros++;
    }
    final List<int> input = [
      for (int i = zeros; i < s.length; i++)
        _alphabetIndex[s.codeUnitAt(i)] ?? -1
    ];
    if (input.contains(-1)) {
      throw Exception('Invalid Base58 input');
    }
    final List<int> decoded = [];
    int start = 0;
    while (start < input.length) {
      int carry = 0;
      for (int i = start; i < input.length; i++) {
        int x = input[i] + carry * 58;
        input[i] = x >> 8;
        carry = x & 0xff;
      }
      decoded.add(carry);
      while (start < input.length && input[start] == 0) {
        start++;
      }
    }
    final List<int> result = List<int>.filled(zeros + decoded.length, 0);
    for (int i = 0; i < decoded.length; i++) {
      result[result.length - 1 - i] = decoded[i];
    }
    return result;
  }
}
