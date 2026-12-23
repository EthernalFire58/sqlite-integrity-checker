# Added to SQLite's test/tester.tcl by run.sh. Saves the database after every test case.
proc snap_db {name} {
  global snapN snapSeen
  if {![info exists ::env(SNAPDIR)]} return
  if {![info exists snapN]} { set snapN 0 }
  if {$snapN>=250} return
  catch {
    foreach f {test.db test2.db} {
      if {![file exists $f]} continue
      set sz [file size $f]
      if {$sz<512 || $sz>4000000} continue
      # Unfinished transactions; a checker has to leave those to SQLite.
      if {[file exists $f-journal] && [file size $f-journal]>0} continue
      set wal [expr {[file exists $f-wal] && [file size $f-wal]>32}]
      set h [md5file $f]
      if {$wal} { append h [md5file $f-wal] }
      if {[info exists snapSeen($h)]} continue
      set snapSeen($h) 1
      incr snapN
      set out $::env(SNAPDIR)-$snapN.db
      file copy -force $f $out
      if {$wal} { file copy -force $f-wal $out-wal }
    }
  }
}
