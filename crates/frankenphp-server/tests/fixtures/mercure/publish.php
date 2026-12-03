<?php

echo mercure_publish('https://example.com/books/1', $_GET['data'] ?? 'from php');
