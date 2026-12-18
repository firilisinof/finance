-- retain the original evidence when the operator reopens a conflicting match
ALTER TABLE agent_link ADD COLUMN reopened_on TEXT;
