WITH RECURSIVE
{reach},
roots AS (
    -- The newest selected commit with each tree stands for that tree.
    SELECT tree, c.id AS witness, max(c.committed) AS at
    FROM reach JOIN commits c ON c.id=reach.id GROUP BY tree
),
{paths},
versions AS (
    SELECT path, blob, witness, max(at) AS at
    FROM candidates
    WHERE ?3='' OR path=?3 OR substr(path,1,length(?3)+1)=?3||'/'
    GROUP BY path,blob
)
SELECT path,witness,blob FROM versions ORDER BY at DESC,witness,path,blob
