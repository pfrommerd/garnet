WITH RECURSIVE
{reach},
roots AS (
    SELECT tree, coalesce(max(c.id) FILTER (WHERE c.id=?1), min(c.id)) AS witness
    FROM reach JOIN commits c ON c.id=reach.id GROUP BY tree
),
{paths},
versions AS (
    SELECT path, blob, coalesce(max(witness) FILTER (WHERE witness=?1), min(witness)) AS witness
    FROM candidates
    WHERE ?3='' OR path=?3 OR substr(path,1,length(?3)+1)=?3||'/'
    GROUP BY path,blob
)
SELECT path,witness,blob FROM versions ORDER BY witness=?1 DESC,path,blob
